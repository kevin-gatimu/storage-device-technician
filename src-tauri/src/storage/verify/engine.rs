//! Fake-capacity and surface verification engine (`FastProbe` and `FullSurface`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::storage::{StorageDevice, assert_destructive_allowed};

use super::device::{AlignedBuf, BlockDevice};
use super::pattern::{SectorCheck, fill_chunk, fill_sector, generate_run_seed, verify_sector};

/// Number of buckets emitted in the sector health heatmap (64–128 range).
pub const HEATMAP_BUCKETS: usize = 64;

/// Chunk latency threshold above which a chunk is classified as `SectorHealth::Slow`.
const SLOW_CHUNK_THRESHOLD: Duration = Duration::from_millis(100);

/// Default streaming chunk size (1 MiB) for `FullSurface` verification.
const FULL_SURFACE_CHUNK_BYTES: usize = 1024 * 1024;

/// Verification strategy selected by the user.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VerifyMode {
    /// Non-exhaustive power-of-two + binary-search probe to rapidly detect fake capacity.
    FastProbe,
    /// Full-surface sequential write + read-back verification across every sector.
    FullSurface,
}

/// Lifecycle phase emitted in `VerifyProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VerifyPhase {
    Probing,
    Writing,
    Verifying,
    Complete,
    Cancelled,
}

/// Health classification for a bucket in the verification heatmap.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SectorHealth {
    Untested,
    Written,
    Healthy,
    Slow,
    Corrupted,
    Wraparound,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyProgressEvent {
    pub phase: VerifyPhase,
    pub percent: f64,
    pub processed_bytes: u64,
    pub total_bytes: u64,
    pub throughput_mb_per_sec: f64,
    pub usable_bytes_estimate: u64,
    pub corrupted_blocks: u64,
    pub heatmap: Vec<SectorHealth>,
}

/// Final summary returned when verification completes or is cancelled.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyReport {
    pub device_id: String,
    pub mode: VerifyMode,
    pub reported_bytes: u64,
    pub usable_bytes: u64,
    pub is_fake_or_faulty: bool,
    pub wraparound_detected: bool,
    pub corrupted_blocks: u64,
    pub slow_blocks: u64,
    pub avg_write_mb_per_sec: f64,
    pub avg_read_mb_per_sec: f64,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    pub summary: String,
    pub heatmap: Vec<SectorHealth>,
}

/// Runs fake-capacity or full-surface verification against `block_dev`.
///
/// Always enforces `storage::assert_destructive_allowed(device_meta)` before touching the device.
pub fn run_verify<D: BlockDevice, F: FnMut(VerifyProgressEvent)>(
    device_meta: &StorageDevice,
    block_dev: &mut D,
    mode: VerifyMode,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<VerifyReport, String> {
    assert_destructive_allowed(device_meta)?;

    let sector_size = u64::from(block_dev.sector_size());
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Unsupported logical sector size {sector_size} on '{}'",
            device_meta.id
        ));
    }

    let reported_bytes = block_dev.size_bytes();
    let total_sectors = reported_bytes / sector_size;
    if total_sectors == 0 {
        return Err(format!(
            "Device '{}' reported size ({reported_bytes} bytes) is smaller than one sector",
            device_meta.id
        ));
    }

    let run_seed = generate_run_seed();
    let started = Instant::now();

    match mode {
        VerifyMode::FastProbe => run_fast_probe(
            device_meta,
            block_dev,
            reported_bytes,
            sector_size,
            total_sectors,
            run_seed,
            started,
            cancel,
            &mut on_progress,
        ),
        VerifyMode::FullSurface => run_full_surface(
            device_meta,
            block_dev,
            reported_bytes,
            sector_size,
            total_sectors,
            run_seed,
            started,
            cancel,
            &mut on_progress,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_fast_probe<D: BlockDevice, F: FnMut(VerifyProgressEvent)>(
    device_meta: &StorageDevice,
    block_dev: &mut D,
    reported_bytes: u64,
    sector_size: u64,
    total_sectors: u64,
    run_seed: u64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<VerifyReport, String> {
    let sec_usize = sector_size as usize;
    let mut heatmap = vec![SectorHealth::Untested; HEATMAP_BUCKETS];
    let mut io_stats = ProbeIoStats::default();
    let mut corrupted_blocks: u64 = 0;
    let mut wraparound_detected = false;

    if is_cancelled(cancel) {
        return Ok(build_cancelled_report(
            device_meta,
            VerifyMode::FastProbe,
            reported_bytes,
            0,
            false,
            false,
            0,
            0,
            &io_stats,
            started,
            heatmap,
            on_progress,
        ));
    }

    let mut write_buf = AlignedBuf::new(sec_usize, sec_usize)?;
    let mut read_buf = AlignedBuf::new(sec_usize, sec_usize)?;

    // Establish an anchor block at the start of the disk to catch wrap-around aliasing.
    let mut anchor_count = total_sectors.min(64);
    let mut anchor_write = AlignedBuf::new((anchor_count as usize) * sec_usize, sec_usize)?;
    let mut anchor_read = AlignedBuf::new((anchor_count as usize) * sec_usize, sec_usize)?;

    fill_chunk(anchor_write.as_mut_slice(), run_seed, 0, sec_usize);
    write_timed(block_dev, 0, anchor_write.as_slice(), &mut io_stats)?;
    block_dev.sync_all()?;
    read_timed(block_dev, 0, anchor_read.as_mut_slice(), &mut io_stats)?;

    let anchor_all_ok = (0..anchor_count as usize).all(|i| {
        let slice = &anchor_read.as_slice()[i * sec_usize..(i + 1) * sec_usize];
        verify_sector(slice, run_seed, i as u64) == SectorCheck::Healthy
    });

    if !anchor_all_ok {
        // Fall back to single-sector anchor at LBA 0 so drives smaller than 64 sectors still probe cleanly.
        anchor_count = 1;
        fill_sector(write_buf.as_mut_slice(), run_seed, 0);
        write_timed(block_dev, 0, write_buf.as_slice(), &mut io_stats)?;
        block_dev.sync_all()?;
        read_timed(block_dev, 0, read_buf.as_mut_slice(), &mut io_stats)?;

        match verify_sector(read_buf.as_slice(), run_seed, 0) {
            SectorCheck::Healthy => {
                update_heatmap(&mut heatmap, total_sectors, 0, SectorHealth::Healthy);
            }
            SectorCheck::Wraparound { .. } => {
                wraparound_detected = true;
                corrupted_blocks += 1;
                update_heatmap(&mut heatmap, total_sectors, 0, SectorHealth::Wraparound);
                return Ok(finalize_fast_probe(
                    device_meta,
                    reported_bytes,
                    0,
                    true,
                    wraparound_detected,
                    corrupted_blocks,
                    &io_stats,
                    started,
                    heatmap,
                    on_progress,
                ));
            }
            SectorCheck::Corrupted => {
                corrupted_blocks += 1;
                update_heatmap(&mut heatmap, total_sectors, 0, SectorHealth::Corrupted);
                return Ok(finalize_fast_probe(
                    device_meta,
                    reported_bytes,
                    0,
                    true,
                    wraparound_detected,
                    corrupted_blocks,
                    &io_stats,
                    started,
                    heatmap,
                    on_progress,
                ));
            }
        }
    } else {
        for s in 0..anchor_count {
            update_heatmap(&mut heatmap, total_sectors, s, SectorHealth::Healthy);
        }
    }

    if total_sectors <= anchor_count {
        return Ok(finalize_fast_probe(
            device_meta,
            reported_bytes,
            reported_bytes,
            false,
            false,
            0,
            &io_stats,
            started,
            heatmap,
            on_progress,
        ));
    }

    let mut lo = anchor_count - 1;
    let mut hi: Option<u64> = None;
    let mut written_anchors: Vec<u64> = Vec::new();
    let ramp = build_probe_ramp(anchor_count, total_sectors);
    let max_steps = ramp.len() + 64;
    let mut step = 0usize;

    let mut ctx = ProbeContext {
        run_seed,
        sector_size,
        sec_usize,
        anchor_count,
        write_buf: &mut write_buf,
        read_buf: &mut read_buf,
        anchor_write: &mut anchor_write,
        anchor_read: &mut anchor_read,
        written_anchors: &mut written_anchors,
        io_stats: &mut io_stats,
    };

    for &probe_lba in &ramp {
        if is_cancelled(cancel) {
            return Ok(build_cancelled_report(
                device_meta,
                VerifyMode::FastProbe,
                reported_bytes,
                (lo + 1) * sector_size,
                wraparound_detected || corrupted_blocks > 0,
                wraparound_detected,
                corrupted_blocks,
                0,
                ctx.io_stats,
                started,
                heatmap,
                on_progress,
            ));
        }

        step += 1;
        match probe_and_check_anchors(block_dev, &mut ctx, probe_lba)? {
            ProbeOutcome::Healthy => {
                lo = probe_lba;
                ctx.written_anchors.push(probe_lba);
                update_heatmap(
                    &mut heatmap,
                    total_sectors,
                    probe_lba,
                    SectorHealth::Healthy,
                );
            }
            ProbeOutcome::Wraparound => {
                wraparound_detected = true;
                corrupted_blocks += 1;
                hi = Some(probe_lba);
                update_heatmap(
                    &mut heatmap,
                    total_sectors,
                    probe_lba,
                    SectorHealth::Wraparound,
                );
                restore_anchors(block_dev, &mut ctx)?;
                break;
            }
            ProbeOutcome::Corrupted => {
                corrupted_blocks += 1;
                hi = Some(probe_lba);
                update_heatmap(
                    &mut heatmap,
                    total_sectors,
                    probe_lba,
                    SectorHealth::Corrupted,
                );
                restore_anchors(block_dev, &mut ctx)?;
                break;
            }
        }

        emit_probe_progress(
            on_progress,
            step,
            max_steps,
            (lo + 1) * sector_size,
            reported_bytes,
            ctx.io_stats,
            corrupted_blocks,
            &heatmap,
        );
    }

    if let Some(mut upper) = hi {
        while lo + 1 < upper {
            if is_cancelled(cancel) {
                return Ok(build_cancelled_report(
                    device_meta,
                    VerifyMode::FastProbe,
                    reported_bytes,
                    (lo + 1) * sector_size,
                    true,
                    wraparound_detected,
                    corrupted_blocks,
                    0,
                    ctx.io_stats,
                    started,
                    heatmap,
                    on_progress,
                ));
            }

            let mid = lo + (upper - lo) / 2;
            step += 1;

            match probe_and_check_anchors(block_dev, &mut ctx, mid)? {
                ProbeOutcome::Healthy => {
                    lo = mid;
                    ctx.written_anchors.push(mid);
                    update_heatmap(&mut heatmap, total_sectors, mid, SectorHealth::Healthy);
                }
                ProbeOutcome::Wraparound => {
                    wraparound_detected = true;
                    corrupted_blocks += 1;
                    upper = mid;
                    update_heatmap(&mut heatmap, total_sectors, mid, SectorHealth::Wraparound);
                    restore_anchors(block_dev, &mut ctx)?;
                }
                ProbeOutcome::Corrupted => {
                    corrupted_blocks += 1;
                    upper = mid;
                    update_heatmap(&mut heatmap, total_sectors, mid, SectorHealth::Corrupted);
                    restore_anchors(block_dev, &mut ctx)?;
                }
            }

            emit_probe_progress(
                on_progress,
                step,
                max_steps,
                (lo + 1) * sector_size,
                reported_bytes,
                ctx.io_stats,
                corrupted_blocks,
                &heatmap,
            );
        }

        let usable_sectors = lo + 1;
        let usable_bytes = usable_sectors * sector_size;
        let tail_health = if wraparound_detected {
            SectorHealth::Wraparound
        } else {
            SectorHealth::Corrupted
        };
        for (bucket_idx, bucket) in heatmap.iter_mut().enumerate() {
            let bucket_start =
                ((bucket_idx as u128 * total_sectors as u128) / HEATMAP_BUCKETS as u128) as u64;
            if bucket_start >= usable_sectors {
                *bucket = merge_health(*bucket, tail_health);
            }
        }

        Ok(finalize_fast_probe(
            device_meta,
            reported_bytes,
            usable_bytes,
            true,
            wraparound_detected,
            corrupted_blocks,
            ctx.io_stats,
            started,
            heatmap,
            on_progress,
        ))
    } else {
        Ok(finalize_fast_probe(
            device_meta,
            reported_bytes,
            reported_bytes,
            false,
            false,
            0,
            ctx.io_stats,
            started,
            heatmap,
            on_progress,
        ))
    }
}

struct ProbeContext<'a> {
    run_seed: u64,
    sector_size: u64,
    sec_usize: usize,
    anchor_count: u64,
    write_buf: &'a mut AlignedBuf,
    read_buf: &'a mut AlignedBuf,
    anchor_write: &'a mut AlignedBuf,
    anchor_read: &'a mut AlignedBuf,
    written_anchors: &'a mut Vec<u64>,
    io_stats: &'a mut ProbeIoStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeOutcome {
    Healthy,
    Wraparound,
    Corrupted,
}

fn build_probe_ramp(anchor_count: u64, total_sectors: u64) -> Vec<u64> {
    let mut ramp = Vec::new();
    let last_lba = total_sectors - 1;
    let mut lba = anchor_count;
    while lba < last_lba {
        ramp.push(lba);
        match lba.checked_mul(2) {
            Some(next) => lba = next,
            None => break,
        }
    }
    if ramp.last().copied() != Some(last_lba) && last_lba >= anchor_count {
        ramp.push(last_lba);
    }
    ramp
}

fn probe_and_check_anchors<D: BlockDevice>(
    block_dev: &mut D,
    ctx: &mut ProbeContext<'_>,
    lba: u64,
) -> Result<ProbeOutcome, String> {
    fill_sector(ctx.write_buf.as_mut_slice(), ctx.run_seed, lba);
    write_timed(
        block_dev,
        lba * ctx.sector_size,
        ctx.write_buf.as_slice(),
        ctx.io_stats,
    )?;
    block_dev.sync_all()?;

    read_timed(
        block_dev,
        lba * ctx.sector_size,
        ctx.read_buf.as_mut_slice(),
        ctx.io_stats,
    )?;

    match verify_sector(ctx.read_buf.as_slice(), ctx.run_seed, lba) {
        SectorCheck::Healthy => {}
        SectorCheck::Wraparound { .. } => return Ok(ProbeOutcome::Wraparound),
        SectorCheck::Corrupted => return Ok(ProbeOutcome::Corrupted),
    }

    // Re-read the leading anchor block to detect aliasing onto the start of the device.
    let anchor_bytes = (ctx.anchor_count as usize) * ctx.sec_usize;
    read_timed(
        block_dev,
        0,
        &mut ctx.anchor_read.as_mut_slice()[..anchor_bytes],
        ctx.io_stats,
    )?;
    for i in 0..ctx.anchor_count as usize {
        let slice = &ctx.anchor_read.as_slice()[i * ctx.sec_usize..(i + 1) * ctx.sec_usize];
        match verify_sector(slice, ctx.run_seed, i as u64) {
            SectorCheck::Healthy => {}
            SectorCheck::Wraparound { .. } => return Ok(ProbeOutcome::Wraparound),
            SectorCheck::Corrupted => return Ok(ProbeOutcome::Corrupted),
        }
    }

    // Also re-verify all earlier probe anchors to catch non-power-of-two wraparound moduli.
    for &anchor_lba in ctx.written_anchors.iter() {
        read_timed(
            block_dev,
            anchor_lba * ctx.sector_size,
            ctx.read_buf.as_mut_slice(),
            ctx.io_stats,
        )?;
        match verify_sector(ctx.read_buf.as_slice(), ctx.run_seed, anchor_lba) {
            SectorCheck::Healthy => {}
            SectorCheck::Wraparound { .. } => return Ok(ProbeOutcome::Wraparound),
            SectorCheck::Corrupted => return Ok(ProbeOutcome::Corrupted),
        }
    }

    Ok(ProbeOutcome::Healthy)
}

fn restore_anchors<D: BlockDevice>(
    block_dev: &mut D,
    ctx: &mut ProbeContext<'_>,
) -> Result<(), String> {
    let anchor_bytes = (ctx.anchor_count as usize) * ctx.sec_usize;
    fill_chunk(
        &mut ctx.anchor_write.as_mut_slice()[..anchor_bytes],
        ctx.run_seed,
        0,
        ctx.sec_usize,
    );
    write_timed(
        block_dev,
        0,
        &ctx.anchor_write.as_slice()[..anchor_bytes],
        ctx.io_stats,
    )?;

    for &anchor_lba in ctx.written_anchors.iter() {
        fill_sector(ctx.write_buf.as_mut_slice(), ctx.run_seed, anchor_lba);
        write_timed(
            block_dev,
            anchor_lba * ctx.sector_size,
            ctx.write_buf.as_slice(),
            ctx.io_stats,
        )?;
    }

    block_dev.sync_all()
}

#[allow(clippy::too_many_arguments)]
fn run_full_surface<D: BlockDevice, F: FnMut(VerifyProgressEvent)>(
    device_meta: &StorageDevice,
    block_dev: &mut D,
    reported_bytes: u64,
    sector_size: u64,
    total_sectors: u64,
    run_seed: u64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<VerifyReport, String> {
    let addressable_bytes = total_sectors * sector_size;
    let chunk_bytes = select_chunk_bytes(addressable_bytes, sector_size);
    let sec_usize = sector_size as usize;

    let mut write_buf = AlignedBuf::new(chunk_bytes, sec_usize)?;
    let mut read_buf = AlignedBuf::new(chunk_bytes, sec_usize)?;
    let mut heatmap = vec![SectorHealth::Untested; HEATMAP_BUCKETS];
    let mut io_stats = ProbeIoStats::default();
    let mut slow_blocks: u64 = 0;

    // Pass 1: Write deterministic offset-seeded pattern across the entire addressable surface.
    let mut offset: u64 = 0;
    while offset < addressable_bytes {
        if is_cancelled(cancel) {
            return Ok(build_cancelled_report(
                device_meta,
                VerifyMode::FullSurface,
                reported_bytes,
                0,
                false,
                false,
                0,
                slow_blocks,
                &io_stats,
                started,
                heatmap,
                on_progress,
            ));
        }

        let len = (chunk_bytes as u64).min(addressable_bytes - offset) as usize;
        let start_lba = offset / sector_size;
        let sectors_in_chunk = (len / sec_usize) as u64;

        fill_chunk(
            &mut write_buf.as_mut_slice()[..len],
            run_seed,
            start_lba,
            sec_usize,
        );

        let dt = write_timed(
            block_dev,
            offset,
            &write_buf.as_slice()[..len],
            &mut io_stats,
        )?;
        let write_health = if dt > SLOW_CHUNK_THRESHOLD {
            slow_blocks += 1;
            SectorHealth::Slow
        } else {
            SectorHealth::Written
        };
        update_heatmap_range(
            &mut heatmap,
            total_sectors,
            start_lba,
            start_lba + sectors_in_chunk,
            write_health,
        );

        offset += len as u64;
        let percent = (offset as f64 / addressable_bytes as f64) * 50.0;
        on_progress(VerifyProgressEvent {
            phase: VerifyPhase::Writing,
            percent,
            processed_bytes: offset,
            total_bytes: addressable_bytes,
            throughput_mb_per_sec: io_stats.write_mb_per_sec(),
            usable_bytes_estimate: 0,
            corrupted_blocks: 0,
            heatmap: heatmap.clone(),
        });
    }

    block_dev.sync_all()?;

    // Pass 2: Read back and verify every sector, tracking wrap-around period in O(1) memory.
    let mut corrupted_blocks: u64 = 0;
    let mut wraparound_detected = false;
    let mut healthy_bytes_total: u64 = 0;
    let mut wrap_anchor: Option<(u64, u64)> = None;
    let mut wrap_period_sectors: Option<u64> = None;

    offset = 0;
    while offset < addressable_bytes {
        if is_cancelled(cancel) {
            let usable_so_far = if wraparound_detected {
                wrap_period_sectors
                    .map(|s| s * sector_size)
                    .unwrap_or(healthy_bytes_total)
            } else {
                healthy_bytes_total
            };
            return Ok(build_cancelled_report(
                device_meta,
                VerifyMode::FullSurface,
                reported_bytes,
                usable_so_far,
                wraparound_detected || corrupted_blocks > 0,
                wraparound_detected,
                corrupted_blocks,
                slow_blocks,
                &io_stats,
                started,
                heatmap,
                on_progress,
            ));
        }

        let len = (chunk_bytes as u64).min(addressable_bytes - offset) as usize;
        let start_lba = offset / sector_size;

        let dt = read_timed(
            block_dev,
            offset,
            &mut read_buf.as_mut_slice()[..len],
            &mut io_stats,
        )?;
        let chunk_slow = dt > SLOW_CHUNK_THRESHOLD;
        if chunk_slow {
            slow_blocks += 1;
        }

        for (i, sec_slice) in read_buf.as_slice()[..len]
            .chunks_exact(sec_usize)
            .enumerate()
        {
            let lba = start_lba + i as u64;
            match verify_sector(sec_slice, run_seed, lba) {
                SectorCheck::Healthy => {
                    healthy_bytes_total += sector_size;
                    if let Some((e0, f0)) = wrap_anchor
                        && wrap_period_sectors.is_none()
                        && lba > e0
                        && lba == f0
                    {
                        wrap_period_sectors = Some(lba - e0);
                    }
                    let health = if chunk_slow {
                        SectorHealth::Slow
                    } else {
                        SectorHealth::Healthy
                    };
                    update_heatmap(&mut heatmap, total_sectors, lba, health);
                }
                SectorCheck::Wraparound { found_lba } => {
                    wraparound_detected = true;
                    corrupted_blocks += 1;
                    match wrap_anchor {
                        None => wrap_anchor = Some((lba, found_lba)),
                        Some((e0, f0))
                            if wrap_period_sectors.is_none() && lba > e0 && found_lba == f0 =>
                        {
                            wrap_period_sectors = Some(lba - e0);
                        }
                        _ => {}
                    }
                    update_heatmap(&mut heatmap, total_sectors, lba, SectorHealth::Wraparound);
                }
                SectorCheck::Corrupted => {
                    corrupted_blocks += 1;
                    update_heatmap(&mut heatmap, total_sectors, lba, SectorHealth::Corrupted);
                }
            }
        }

        offset += len as u64;
        let usable_estimate = if wraparound_detected {
            wrap_period_sectors
                .map(|s| s * sector_size)
                .unwrap_or(healthy_bytes_total)
        } else {
            healthy_bytes_total
        };
        let percent = 50.0 + (offset as f64 / addressable_bytes as f64) * 50.0;

        on_progress(VerifyProgressEvent {
            phase: VerifyPhase::Verifying,
            percent,
            processed_bytes: offset,
            total_bytes: addressable_bytes,
            throughput_mb_per_sec: io_stats.read_mb_per_sec(),
            usable_bytes_estimate: usable_estimate,
            corrupted_blocks,
            heatmap: heatmap.clone(),
        });
    }

    let usable_bytes = if wraparound_detected {
        wrap_period_sectors
            .map(|s| s * sector_size)
            .unwrap_or(healthy_bytes_total)
    } else if corrupted_blocks == 0 && addressable_bytes == reported_bytes {
        reported_bytes
    } else {
        healthy_bytes_total
    };

    let is_fake_or_faulty =
        wraparound_detected || corrupted_blocks > 0 || usable_bytes < reported_bytes;

    let avg_write_mb_per_sec = io_stats.write_mb_per_sec();
    let avg_read_mb_per_sec = io_stats.read_mb_per_sec();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let summary = format_summary(
        VerifyMode::FullSurface,
        reported_bytes,
        usable_bytes,
        is_fake_or_faulty,
        wraparound_detected,
        corrupted_blocks,
        slow_blocks,
    );

    on_progress(VerifyProgressEvent {
        phase: VerifyPhase::Complete,
        percent: 100.0,
        processed_bytes: addressable_bytes,
        total_bytes: addressable_bytes,
        throughput_mb_per_sec: avg_read_mb_per_sec,
        usable_bytes_estimate: usable_bytes,
        corrupted_blocks,
        heatmap: heatmap.clone(),
    });

    Ok(VerifyReport {
        device_id: device_meta.id.clone(),
        mode: VerifyMode::FullSurface,
        reported_bytes,
        usable_bytes,
        is_fake_or_faulty,
        wraparound_detected,
        corrupted_blocks,
        slow_blocks,
        avg_write_mb_per_sec,
        avg_read_mb_per_sec,
        elapsed_ms,
        cancelled: false,
        summary,
        heatmap,
    })
}

fn select_chunk_bytes(addressable_bytes: u64, sector_size: u64) -> usize {
    let target = if addressable_bytes >= 4 * FULL_SURFACE_CHUNK_BYTES as u64 {
        FULL_SURFACE_CHUNK_BYTES as u64
    } else {
        (addressable_bytes / 16).max(sector_size)
    };
    let aligned = ((target / sector_size) * sector_size).max(sector_size);
    aligned
        .min(addressable_bytes)
        .min(FULL_SURFACE_CHUNK_BYTES as u64) as usize
}

#[derive(Default)]
struct ProbeIoStats {
    write_bytes: u64,
    write_elapsed: Duration,
    read_bytes: u64,
    read_elapsed: Duration,
}

impl ProbeIoStats {
    fn write_mb_per_sec(&self) -> f64 {
        bytes_per_sec_mb(self.write_bytes, self.write_elapsed)
    }

    fn read_mb_per_sec(&self) -> f64 {
        bytes_per_sec_mb(self.read_bytes, self.read_elapsed)
    }
}

fn bytes_per_sec_mb(bytes: u64, elapsed: Duration) -> f64 {
    if bytes == 0 {
        return 0.0;
    }
    let secs = elapsed.as_secs_f64().max(1e-6);
    (bytes as f64 / (1024.0 * 1024.0)) / secs
}

fn write_timed<D: BlockDevice>(
    block_dev: &mut D,
    offset: u64,
    buf: &[u8],
    stats: &mut ProbeIoStats,
) -> Result<Duration, String> {
    let t0 = Instant::now();
    block_dev.write_at(offset, buf)?;
    let dt = t0.elapsed();
    stats.write_bytes += buf.len() as u64;
    stats.write_elapsed += dt;
    Ok(dt)
}

fn read_timed<D: BlockDevice>(
    block_dev: &mut D,
    offset: u64,
    buf: &mut [u8],
    stats: &mut ProbeIoStats,
) -> Result<Duration, String> {
    let t0 = Instant::now();
    block_dev.read_at(offset, buf)?;
    let dt = t0.elapsed();
    stats.read_bytes += buf.len() as u64;
    stats.read_elapsed += dt;
    Ok(dt)
}

fn is_cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Acquire)
}

#[allow(clippy::too_many_arguments)]
fn emit_probe_progress<F: FnMut(VerifyProgressEvent)>(
    on_progress: &mut F,
    step: usize,
    max_steps: usize,
    usable_estimate: u64,
    reported_bytes: u64,
    io_stats: &ProbeIoStats,
    corrupted_blocks: u64,
    heatmap: &[SectorHealth],
) {
    let percent = ((step as f64 / max_steps.max(1) as f64) * 95.0).min(95.0);
    on_progress(VerifyProgressEvent {
        phase: VerifyPhase::Probing,
        percent,
        processed_bytes: io_stats.write_bytes,
        total_bytes: reported_bytes,
        throughput_mb_per_sec: io_stats.read_mb_per_sec().max(io_stats.write_mb_per_sec()),
        usable_bytes_estimate: usable_estimate,
        corrupted_blocks,
        heatmap: heatmap.to_vec(),
    });
}

#[allow(clippy::too_many_arguments)]
fn finalize_fast_probe<F: FnMut(VerifyProgressEvent)>(
    device_meta: &StorageDevice,
    reported_bytes: u64,
    usable_bytes: u64,
    is_fake_or_faulty: bool,
    wraparound_detected: bool,
    corrupted_blocks: u64,
    io_stats: &ProbeIoStats,
    started: Instant,
    heatmap: Vec<SectorHealth>,
    on_progress: &mut F,
) -> VerifyReport {
    let avg_write_mb_per_sec = io_stats.write_mb_per_sec();
    let avg_read_mb_per_sec = io_stats.read_mb_per_sec();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let summary = format_summary(
        VerifyMode::FastProbe,
        reported_bytes,
        usable_bytes,
        is_fake_or_faulty,
        wraparound_detected,
        corrupted_blocks,
        0,
    );

    on_progress(VerifyProgressEvent {
        phase: VerifyPhase::Complete,
        percent: 100.0,
        processed_bytes: reported_bytes,
        total_bytes: reported_bytes,
        throughput_mb_per_sec: avg_read_mb_per_sec.max(avg_write_mb_per_sec),
        usable_bytes_estimate: usable_bytes,
        corrupted_blocks,
        heatmap: heatmap.clone(),
    });

    VerifyReport {
        device_id: device_meta.id.clone(),
        mode: VerifyMode::FastProbe,
        reported_bytes,
        usable_bytes,
        is_fake_or_faulty,
        wraparound_detected,
        corrupted_blocks,
        slow_blocks: 0,
        avg_write_mb_per_sec,
        avg_read_mb_per_sec,
        elapsed_ms,
        cancelled: false,
        summary,
        heatmap,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cancelled_report<F: FnMut(VerifyProgressEvent)>(
    device_meta: &StorageDevice,
    mode: VerifyMode,
    reported_bytes: u64,
    usable_bytes: u64,
    is_fake_or_faulty: bool,
    wraparound_detected: bool,
    corrupted_blocks: u64,
    slow_blocks: u64,
    io_stats: &ProbeIoStats,
    started: Instant,
    heatmap: Vec<SectorHealth>,
    on_progress: &mut F,
) -> VerifyReport {
    let avg_write_mb_per_sec = io_stats.write_mb_per_sec();
    let avg_read_mb_per_sec = io_stats.read_mb_per_sec();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    on_progress(VerifyProgressEvent {
        phase: VerifyPhase::Cancelled,
        percent: 0.0,
        processed_bytes: io_stats.read_bytes.max(io_stats.write_bytes),
        total_bytes: reported_bytes,
        throughput_mb_per_sec: avg_read_mb_per_sec.max(avg_write_mb_per_sec),
        usable_bytes_estimate: usable_bytes,
        corrupted_blocks,
        heatmap: heatmap.clone(),
    });

    VerifyReport {
        device_id: device_meta.id.clone(),
        mode,
        reported_bytes,
        usable_bytes,
        is_fake_or_faulty,
        wraparound_detected,
        corrupted_blocks,
        slow_blocks,
        avg_write_mb_per_sec,
        avg_read_mb_per_sec,
        elapsed_ms,
        cancelled: true,
        summary: format!(
            "Verification cancelled on '{}' ({usable_bytes} of {reported_bytes} bytes checked).",
            device_meta.name
        ),
        heatmap,
    }
}

fn format_summary(
    mode: VerifyMode,
    reported_bytes: u64,
    usable_bytes: u64,
    is_fake_or_faulty: bool,
    wraparound_detected: bool,
    corrupted_blocks: u64,
    slow_blocks: u64,
) -> String {
    let mode_label = match mode {
        VerifyMode::FastProbe => "Fast probe",
        VerifyMode::FullSurface => "Full surface verification",
    };

    if !is_fake_or_faulty {
        if slow_blocks > 0 {
            format!(
                "{mode_label} passed: {usable_bytes} of {reported_bytes} bytes verified ({slow_blocks} slow chunk(s))."
            )
        } else {
            format!(
                "{mode_label} passed: all {usable_bytes} of {reported_bytes} reported bytes verified healthy."
            )
        }
    } else if wraparound_detected {
        format!(
            "{mode_label} detected FAKE CAPACITY (address wrap-around): usable {usable_bytes} bytes vs reported {reported_bytes} bytes."
        )
    } else if usable_bytes < reported_bytes && corrupted_blocks > 0 {
        format!(
            "{mode_label} detected FAULTY/FAKE CAPACITY: usable {usable_bytes} of {reported_bytes} bytes ({corrupted_blocks} corrupted block(s))."
        )
    } else {
        format!(
            "{mode_label} detected {corrupted_blocks} corrupted block(s) out of {reported_bytes} reported bytes."
        )
    }
}

fn health_rank(h: SectorHealth) -> u8 {
    match h {
        SectorHealth::Untested => 0,
        SectorHealth::Written => 1,
        SectorHealth::Healthy => 2,
        SectorHealth::Slow => 3,
        SectorHealth::Corrupted => 4,
        SectorHealth::Wraparound => 5,
    }
}

fn merge_health(existing: SectorHealth, incoming: SectorHealth) -> SectorHealth {
    if health_rank(incoming) > health_rank(existing) {
        incoming
    } else {
        existing
    }
}

fn update_heatmap(
    heatmap: &mut [SectorHealth],
    total_sectors: u64,
    lba: u64,
    health: SectorHealth,
) {
    if heatmap.is_empty() || total_sectors == 0 {
        return;
    }
    let idx = ((lba as u128 * heatmap.len() as u128) / total_sectors as u128)
        .min((heatmap.len() - 1) as u128) as usize;
    heatmap[idx] = merge_health(heatmap[idx], health);
}

fn update_heatmap_range(
    heatmap: &mut [SectorHealth],
    total_sectors: u64,
    start_lba: u64,
    end_lba: u64,
    health: SectorHealth,
) {
    if heatmap.is_empty() || total_sectors == 0 || start_lba >= end_lba {
        return;
    }
    let start_idx = ((start_lba as u128 * heatmap.len() as u128) / total_sectors as u128)
        .min((heatmap.len() - 1) as u128) as usize;
    let end_idx = (((end_lba - 1) as u128 * heatmap.len() as u128) / total_sectors as u128)
        .min((heatmap.len() - 1) as u128) as usize;
    for bucket in &mut heatmap[start_idx..=end_idx] {
        *bucket = merge_health(*bucket, health);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};

    const ONE_MIB: u64 = 1024 * 1024;
    const FOUR_MIB: u64 = 4 * ONE_MIB;

    fn test_usb_device(reported_bytes: u64, is_system_disk: bool) -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive1".into(),
            name: "Test USB Flash".into(),
            bus_type: "USB".into(),
            reported_bytes,
            logical_sector_size: 512,
            removable: !is_system_disk,
            is_system_disk,
            mount_points: if is_system_disk {
                vec!["C:\\".into()]
            } else {
                vec!["E:\\".into()]
            },
            stable_id: None,
        }
    }

    #[test]
    fn healthy_drive_passes_fast_probe_and_full_surface() {
        let meta = test_usb_device(FOUR_MIB, false);
        let cancel = AtomicBool::new(false);

        let mut sim_fast = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Healthy);
        let mut fast_events = Vec::new();
        let fast_report = run_verify(
            &meta,
            &mut sim_fast,
            VerifyMode::FastProbe,
            &cancel,
            |evt| fast_events.push(evt),
        )
        .unwrap();

        assert!(!fast_report.is_fake_or_faulty);
        assert!(!fast_report.wraparound_detected);
        assert!(!fast_report.cancelled);
        assert_eq!(fast_report.usable_bytes, FOUR_MIB);
        assert_eq!(fast_report.corrupted_blocks, 0);
        assert_eq!(fast_report.heatmap.len(), HEATMAP_BUCKETS);
        assert_eq!(
            fast_events.last().map(|e| e.phase),
            Some(VerifyPhase::Complete)
        );

        let mut sim_full = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Healthy);
        let mut full_events = Vec::new();
        let full_report = run_verify(
            &meta,
            &mut sim_full,
            VerifyMode::FullSurface,
            &cancel,
            |evt| full_events.push(evt),
        )
        .unwrap();

        assert!(!full_report.is_fake_or_faulty);
        assert!(!full_report.wraparound_detected);
        assert!(!full_report.cancelled);
        assert_eq!(full_report.usable_bytes, FOUR_MIB);
        assert_eq!(full_report.corrupted_blocks, 0);
        assert!(
            full_report
                .heatmap
                .iter()
                .all(|&h| h == SectorHealth::Healthy)
        );
        assert!(full_events.iter().any(|e| e.phase == VerifyPhase::Writing));
        assert!(
            full_events
                .iter()
                .any(|e| e.phase == VerifyPhase::Verifying)
        );
        assert_eq!(
            full_events.last().map(|e| e.phase),
            Some(VerifyPhase::Complete)
        );
    }

    #[test]
    fn fake_wraparound_drive_detected_by_both_modes_with_exact_usable_bytes() {
        let meta = test_usb_device(FOUR_MIB, false);
        let cancel = AtomicBool::new(false);

        let mut sim_fast = SimBlockDevice::new(
            FOUR_MIB,
            512,
            FaultMode::Wraparound {
                real_bytes: ONE_MIB,
            },
        );
        let fast_report =
            run_verify(&meta, &mut sim_fast, VerifyMode::FastProbe, &cancel, |_| {}).unwrap();

        assert!(fast_report.is_fake_or_faulty);
        assert!(fast_report.wraparound_detected);
        assert_eq!(fast_report.reported_bytes, FOUR_MIB);
        assert_eq!(fast_report.usable_bytes, ONE_MIB);

        let mut sim_full = SimBlockDevice::new(
            FOUR_MIB,
            512,
            FaultMode::Wraparound {
                real_bytes: ONE_MIB,
            },
        );
        let full_report = run_verify(
            &meta,
            &mut sim_full,
            VerifyMode::FullSurface,
            &cancel,
            |_| {},
        )
        .unwrap();

        assert!(full_report.is_fake_or_faulty);
        assert!(full_report.wraparound_detected);
        assert_eq!(full_report.reported_bytes, FOUR_MIB);
        assert_eq!(full_report.usable_bytes, ONE_MIB);
        assert!(full_report.heatmap.contains(&SectorHealth::Wraparound));
    }

    #[test]
    fn fake_non_power_of_two_wraparound_detected_accurately() {
        let real_bytes = ONE_MIB + 512 * 1024; // 1.5 MiB
        let meta = test_usb_device(FOUR_MIB, false);
        let cancel = AtomicBool::new(false);

        let mut sim_fast = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Wraparound { real_bytes });
        let fast_report =
            run_verify(&meta, &mut sim_fast, VerifyMode::FastProbe, &cancel, |_| {}).unwrap();
        assert!(fast_report.is_fake_or_faulty);
        assert!(fast_report.wraparound_detected);
        assert_eq!(fast_report.usable_bytes, real_bytes);

        let mut sim_full = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Wraparound { real_bytes });
        let full_report = run_verify(
            &meta,
            &mut sim_full,
            VerifyMode::FullSurface,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(full_report.is_fake_or_faulty);
        assert!(full_report.wraparound_detected);
        assert_eq!(full_report.usable_bytes, real_bytes);
    }

    #[test]
    fn silent_drop_fake_drive_detected_by_both_modes_with_exact_usable_bytes() {
        let meta = test_usb_device(FOUR_MIB, false);
        let cancel = AtomicBool::new(false);

        let mut sim_fast = SimBlockDevice::new(
            FOUR_MIB,
            512,
            FaultMode::SilentDrop {
                real_bytes: ONE_MIB,
            },
        );
        let fast_report =
            run_verify(&meta, &mut sim_fast, VerifyMode::FastProbe, &cancel, |_| {}).unwrap();

        assert!(fast_report.is_fake_or_faulty);
        assert!(!fast_report.wraparound_detected);
        assert_eq!(fast_report.usable_bytes, ONE_MIB);

        let mut sim_full = SimBlockDevice::new(
            FOUR_MIB,
            512,
            FaultMode::SilentDrop {
                real_bytes: ONE_MIB,
            },
        );
        let full_report = run_verify(
            &meta,
            &mut sim_full,
            VerifyMode::FullSurface,
            &cancel,
            |_| {},
        )
        .unwrap();

        assert!(full_report.is_fake_or_faulty);
        assert!(!full_report.wraparound_detected);
        assert_eq!(full_report.usable_bytes, ONE_MIB);
        assert!(full_report.corrupted_blocks > 0);
    }

    #[test]
    fn bad_sector_corruption_reported_by_full_surface() {
        let meta = test_usb_device(2 * ONE_MIB, false);
        let cancel = AtomicBool::new(false);

        let mut sim = SimBlockDevice::new(
            2 * ONE_MIB,
            512,
            FaultMode::BadSectors {
                bad_offsets: vec![512 * 10, 512 * 500, ONE_MIB + 512 * 25],
            },
        );

        let report = run_verify(&meta, &mut sim, VerifyMode::FullSurface, &cancel, |_| {}).unwrap();
        assert!(report.is_fake_or_faulty);
        assert!(!report.wraparound_detected);
        assert_eq!(report.corrupted_blocks, 3);
        assert_eq!(report.usable_bytes, 2 * ONE_MIB - 3 * 512);
        assert!(report.heatmap.contains(&SectorHealth::Corrupted));
    }

    #[test]
    fn refuses_system_disk_without_writing_a_single_byte() {
        let sys_meta = test_usb_device(FOUR_MIB, true);
        let cancel = AtomicBool::new(false);

        for mode in [VerifyMode::FastProbe, VerifyMode::FullSurface] {
            let mut sim = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Healthy);
            let err = run_verify(&sys_meta, &mut sim, mode, &cancel, |_| {}).unwrap_err();
            assert!(err.contains("Refusing destructive operation"));
            assert_eq!(sim.write_count, 0);
            assert_eq!(sim.read_count, 0);
            assert_eq!(sim.sync_count, 0);
        }
    }

    #[test]
    fn preset_cancel_flag_exits_cleanly_without_writes() {
        let meta = test_usb_device(FOUR_MIB, false);
        let cancel = AtomicBool::new(true);

        for mode in [VerifyMode::FastProbe, VerifyMode::FullSurface] {
            let mut sim = SimBlockDevice::new(FOUR_MIB, 512, FaultMode::Healthy);
            let mut events = Vec::new();
            let report = run_verify(&meta, &mut sim, mode, &cancel, |evt| {
                events.push(evt);
            })
            .unwrap();

            assert!(report.cancelled);
            assert_eq!(sim.write_count, 0);
            assert_eq!(events.last().map(|e| e.phase), Some(VerifyPhase::Cancelled));
        }
    }

    #[test]
    fn serde_types_serialize_with_camel_case_fields() {
        let evt = VerifyProgressEvent {
            phase: VerifyPhase::Probing,
            percent: 42.5,
            processed_bytes: 1024,
            total_bytes: 4096,
            throughput_mb_per_sec: 120.0,
            usable_bytes_estimate: 2048,
            corrupted_blocks: 1,
            heatmap: vec![SectorHealth::Healthy, SectorHealth::Wraparound],
        };
        let val = serde_json::to_value(&evt).unwrap();
        let obj = val.as_object().unwrap();
        assert_eq!(obj.get("phase").unwrap(), "probing");
        assert!(obj.contains_key("processedBytes"));
        assert!(obj.contains_key("totalBytes"));
        assert!(obj.contains_key("throughputMbPerSec"));
        assert!(obj.contains_key("usableBytesEstimate"));
        assert!(obj.contains_key("corruptedBlocks"));
        assert_eq!(obj["heatmap"][1], "wraparound");

        let mode: VerifyMode = serde_json::from_str("\"fastProbe\"").unwrap();
        assert_eq!(mode, VerifyMode::FastProbe);
    }

    #[test]
    fn slow_chunk_marked_slow_in_full_surface() {
        let size = 32 * 1024;
        let meta = test_usb_device(size, false);
        let cancel = AtomicBool::new(false);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        sim.add_slow_offset(0, Duration::from_millis(120));

        let report = run_verify(&meta, &mut sim, VerifyMode::FullSurface, &cancel, |_| {}).unwrap();
        assert!(!report.is_fake_or_faulty);
        assert!(report.slow_blocks >= 1);
        assert!(report.heatmap.contains(&SectorHealth::Slow));
        assert_eq!(report.usable_bytes, size);
    }

    #[test]
    fn tiny_wraparound_smaller_than_anchor_detected_by_fast_probe() {
        let reported = 64 * 1024;
        let real = 4 * 1024;
        let meta = test_usb_device(reported, false);
        let cancel = AtomicBool::new(false);
        let mut sim =
            SimBlockDevice::new(reported, 512, FaultMode::Wraparound { real_bytes: real });

        let report = run_verify(&meta, &mut sim, VerifyMode::FastProbe, &cancel, |_| {}).unwrap();
        assert!(report.is_fake_or_faulty);
        assert!(report.wraparound_detected);
        assert_eq!(report.usable_bytes, real);
    }
}
