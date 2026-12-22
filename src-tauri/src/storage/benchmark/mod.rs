//! Direct unbuffered read/write speed benchmark engine (Sequential 1 MiB & Random 4 KiB).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::storage::StorageDevice;
use crate::storage::verify::device::{AlignedBuf, BlockDevice};

/// Maximum sequential transfer chunk size (1 MiB).
const SEQ_CHUNK_BYTES: usize = 1024 * 1024;

/// Minimum random block transfer size (4 KiB).
const RAND_BLOCK_BYTES: u64 = 4096;

/// Deterministic PRNG seeds for write payloads and random LBA selection.
const SEQ_WRITE_SEED: u64 = 0x5345_5157_5249_5445;
const RAND_READ_LBA_SEED: u64 = 0x5241_4E44_344B_5244;
const RAND_WRITE_LBA_SEED: u64 = 0x5241_4E44_344B_5752;
const RAND_WRITE_PAYLOAD_SEED: u64 = 0x5234_4B50_4159_4C44;

/// User-selected configuration for a speed benchmark run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkConfig {
    pub include_writes: bool,
    pub seq_test_bytes: u64,
    pub rand4k_ops: u32,
}

impl Default for BenchmarkConfig {
    fn default() -> Self {
        Self {
            include_writes: false,
            seq_test_bytes: 64 * 1024 * 1024,
            rand4k_ops: 512,
        }
    }
}

/// Active phase emitted in `BenchmarkProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum BenchmarkPhase {
    Seq1mRead,
    Seq1mWrite,
    Rand4kRead,
    Rand4kWrite,
    Complete,
    Cancelled,
}

/// Aggregate throughput, IOPS, and latency percentiles for one benchmark workload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkMetric {
    pub throughput_mb_per_sec: f64,
    pub iops: f64,
    pub latency_p50_ms: f64,
    pub latency_p95_ms: f64,
    pub latency_p99_ms: f64,
    pub bytes_transferred: u64,
    pub ops_completed: u64,
    pub elapsed_ms: u64,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkProgressEvent {
    pub phase: BenchmarkPhase,
    pub percent: f64,
    pub current_mb_per_sec: f64,
    pub current_iops: f64,
}

/// Final benchmark report returned when the run completes or is cancelled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkReport {
    pub device_id: String,
    pub include_writes: bool,
    pub seq1m_read: Option<BenchmarkMetric>,
    pub seq1m_write: Option<BenchmarkMetric>,
    pub rand4k_read: Option<BenchmarkMetric>,
    pub rand4k_write: Option<BenchmarkMetric>,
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

fn fill_prng_bytes(buf: &mut [u8], seed: u64) {
    let mut state = seed;
    let mut offset = 0usize;
    while offset + 8 <= buf.len() {
        let word = splitmix64(&mut state).to_le_bytes();
        buf[offset..offset + 8].copy_from_slice(&word);
        offset += 8;
    }
    if offset < buf.len() {
        let word = splitmix64(&mut state).to_le_bytes();
        let rem = buf.len() - offset;
        buf[offset..].copy_from_slice(&word[..rem]);
    }
}

/// Computes the nearest-rank percentile latency in milliseconds from a sorted microsecond slice.
pub(crate) fn percentile_ms(sorted_us: &[u64], percentile: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let p = percentile.clamp(1, 100);
    let rank = (sorted_us.len() as u128 * p as u128).div_ceil(100) as usize;
    let idx = rank.saturating_sub(1).min(sorted_us.len() - 1);
    sorted_us[idx] as f64 / 1000.0
}

fn build_metric(
    bytes_transferred: u64,
    ops_completed: u64,
    elapsed: Duration,
    latencies_us: &mut [u64],
) -> BenchmarkMetric {
    latencies_us.sort_unstable();
    let secs = elapsed.as_secs_f64();
    let (throughput_mb_per_sec, iops) = compute_rates(bytes_transferred, ops_completed, secs);

    BenchmarkMetric {
        throughput_mb_per_sec,
        iops,
        latency_p50_ms: percentile_ms(latencies_us, 50),
        latency_p95_ms: percentile_ms(latencies_us, 95),
        latency_p99_ms: percentile_ms(latencies_us, 99),
        bytes_transferred,
        ops_completed,
        elapsed_ms: elapsed.as_millis() as u64,
    }
}

fn compute_rates(bytes_transferred: u64, ops_completed: u64, secs: f64) -> (f64, f64) {
    if secs > 0.0 {
        (
            (bytes_transferred as f64 / 1_000_000.0) / secs,
            ops_completed as f64 / secs,
        )
    } else {
        (0.0, 0.0)
    }
}

enum PhaseOutcome {
    Done(BenchmarkMetric),
    Cancelled { percent: f64 },
}

#[derive(Clone, Copy)]
struct PhaseSpan {
    start_pct: f64,
    span_pct: f64,
}

impl PhaseSpan {
    fn at(self, fraction: f64) -> f64 {
        (self.start_pct + fraction.clamp(0.0, 1.0) * self.span_pct).clamp(0.0, 100.0)
    }
}

/// Runs sequential 1 MiB and random 4 KiB read (and optionally write) speed benchmarks.
///
/// When `config.include_writes` is `true`, enforces `storage::assert_destructive_allowed`
/// before performing any device I/O.
pub fn run_benchmark<D: BlockDevice, F: FnMut(BenchmarkProgressEvent)>(
    device_meta: &StorageDevice,
    block_dev: &mut D,
    config: BenchmarkConfig,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<BenchmarkReport, String> {
    if config.include_writes {
        crate::storage::assert_destructive_allowed(device_meta)?;
    }

    let sector_size = block_dev.sector_size();
    let sector_u64 = u64::from(sector_size);
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Unsupported logical sector size {sector_size} on '{}'",
            device_meta.id
        ));
    }

    let device_bytes = block_dev.size_bytes();
    let usable_device_bytes = (device_bytes / sector_u64) * sector_u64;
    if usable_device_bytes < sector_u64 {
        return Err(format!(
            "Device '{}' reported size ({device_bytes} bytes) is smaller than one sector ({sector_size} bytes)",
            device_meta.id
        ));
    }

    if config.seq_test_bytes == 0 && config.rand4k_ops == 0 {
        return Err(
            "Benchmark configuration must request at least one sequential or random operation"
                .into(),
        );
    }

    let started = Instant::now();
    if cancel.load(Ordering::SeqCst) {
        return Ok(build_cancelled_report(
            device_meta,
            config.include_writes,
            None,
            None,
            None,
            None,
            0.0,
            started,
            &mut on_progress,
        ));
    }

    let has_seq = config.seq_test_bytes > 0;
    let has_rand = config.rand4k_ops > 0;
    let active_phases = ((usize::from(has_seq)) + (usize::from(has_rand)))
        * (if config.include_writes { 2 } else { 1 });
    let phase_span = 100.0 / (active_phases as f64);
    let mut phase_index = 0usize;

    let mut next_span = || {
        let span = PhaseSpan {
            start_pct: (phase_index as f64) * phase_span,
            span_pct: phase_span,
        };
        phase_index += 1;
        span
    };

    let mut seq1m_read: Option<BenchmarkMetric> = None;
    let mut seq1m_write: Option<BenchmarkMetric> = None;
    let mut rand4k_read: Option<BenchmarkMetric> = None;
    let mut rand4k_write: Option<BenchmarkMetric> = None;

    if has_seq {
        let target_seq_bytes = ((config.seq_test_bytes / sector_u64) * sector_u64).max(sector_u64);
        let span = next_span();
        match run_seq_phase(
            block_dev,
            usable_device_bytes,
            sector_size,
            target_seq_bytes,
            false,
            BenchmarkPhase::Seq1mRead,
            span,
            cancel,
            &mut on_progress,
        )? {
            PhaseOutcome::Done(metric) => seq1m_read = Some(metric),
            PhaseOutcome::Cancelled { percent } => {
                return Ok(build_cancelled_report(
                    device_meta,
                    config.include_writes,
                    seq1m_read,
                    seq1m_write,
                    rand4k_read,
                    rand4k_write,
                    percent,
                    started,
                    &mut on_progress,
                ));
            }
        }

        if config.include_writes {
            let span = next_span();
            match run_seq_phase(
                block_dev,
                usable_device_bytes,
                sector_size,
                target_seq_bytes,
                true,
                BenchmarkPhase::Seq1mWrite,
                span,
                cancel,
                &mut on_progress,
            )? {
                PhaseOutcome::Done(metric) => seq1m_write = Some(metric),
                PhaseOutcome::Cancelled { percent } => {
                    return Ok(build_cancelled_report(
                        device_meta,
                        config.include_writes,
                        seq1m_read,
                        seq1m_write,
                        rand4k_read,
                        rand4k_write,
                        percent,
                        started,
                        &mut on_progress,
                    ));
                }
            }
        }
    }

    if has_rand {
        let span = next_span();
        match run_rand4k_phase(
            block_dev,
            usable_device_bytes,
            sector_size,
            config.rand4k_ops,
            false,
            BenchmarkPhase::Rand4kRead,
            span,
            cancel,
            &mut on_progress,
        )? {
            PhaseOutcome::Done(metric) => rand4k_read = Some(metric),
            PhaseOutcome::Cancelled { percent } => {
                return Ok(build_cancelled_report(
                    device_meta,
                    config.include_writes,
                    seq1m_read,
                    seq1m_write,
                    rand4k_read,
                    rand4k_write,
                    percent,
                    started,
                    &mut on_progress,
                ));
            }
        }

        if config.include_writes {
            let span = next_span();
            match run_rand4k_phase(
                block_dev,
                usable_device_bytes,
                sector_size,
                config.rand4k_ops,
                true,
                BenchmarkPhase::Rand4kWrite,
                span,
                cancel,
                &mut on_progress,
            )? {
                PhaseOutcome::Done(metric) => rand4k_write = Some(metric),
                PhaseOutcome::Cancelled { percent } => {
                    return Ok(build_cancelled_report(
                        device_meta,
                        config.include_writes,
                        seq1m_read,
                        seq1m_write,
                        rand4k_read,
                        rand4k_write,
                        percent,
                        started,
                        &mut on_progress,
                    ));
                }
            }
        }
    }

    let final_mb_per_sec = seq1m_read
        .as_ref()
        .or(seq1m_write.as_ref())
        .map_or(0.0, |m| m.throughput_mb_per_sec);
    let final_iops = rand4k_read
        .as_ref()
        .or(rand4k_write.as_ref())
        .map_or(0.0, |m| m.iops);

    on_progress(BenchmarkProgressEvent {
        phase: BenchmarkPhase::Complete,
        percent: 100.0,
        current_mb_per_sec: final_mb_per_sec,
        current_iops: final_iops,
    });

    let summary = format_summary(
        device_meta,
        seq1m_read.as_ref(),
        seq1m_write.as_ref(),
        rand4k_read.as_ref(),
        rand4k_write.as_ref(),
    );

    Ok(BenchmarkReport {
        device_id: device_meta.id.clone(),
        include_writes: config.include_writes,
        seq1m_read,
        seq1m_write,
        rand4k_read,
        rand4k_write,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled: false,
        summary,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_seq_phase<D: BlockDevice, F: FnMut(BenchmarkProgressEvent)>(
    block_dev: &mut D,
    usable_device_bytes: u64,
    sector_size: u32,
    target_bytes: u64,
    is_write: bool,
    phase: BenchmarkPhase,
    span: PhaseSpan,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<PhaseOutcome, String> {
    let sector_u64 = u64::from(sector_size);
    let sector_usize = sector_size as usize;
    let raw_chunk_cap = (SEQ_CHUNK_BYTES as u64).min(usable_device_bytes);
    let chunk_cap = ((raw_chunk_cap / sector_u64) * sector_u64).max(sector_u64) as usize;

    let mut buf = AlignedBuf::new(chunk_cap, sector_usize)?;
    if is_write {
        fill_prng_bytes(buf.as_mut_slice(), SEQ_WRITE_SEED);
    }

    let est_chunks = target_bytes.div_ceil(chunk_cap as u64).max(1);
    let report_every = (est_chunks / 64).max(1);
    let mut latencies_us = Vec::with_capacity(est_chunks as usize);
    let mut bytes_done = 0u64;
    let mut ops_done = 0u64;
    let mut offset = 0u64;

    let phase_started = Instant::now();

    while bytes_done < target_bytes {
        if cancel.load(Ordering::SeqCst) {
            let pct = span.at(bytes_done as f64 / target_bytes as f64);
            return Ok(PhaseOutcome::Cancelled { percent: pct });
        }

        if offset + sector_u64 > usable_device_bytes {
            offset = 0;
        }
        let remaining = target_bytes - bytes_done;
        let available_here = usable_device_bytes - offset;
        let raw_len = remaining.min(chunk_cap as u64).min(available_here);
        let chunk_len = ((raw_len / sector_u64) * sector_u64).max(sector_u64) as usize;

        let op_started = Instant::now();
        if is_write {
            block_dev.write_at(offset, &buf.as_slice()[..chunk_len])?;
        } else {
            block_dev.read_at(offset, &mut buf.as_mut_slice()[..chunk_len])?;
        }
        let op_us = op_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;

        latencies_us.push(op_us);
        bytes_done += chunk_len as u64;
        ops_done += 1;
        offset = (offset + chunk_len as u64) % usable_device_bytes;

        if ops_done.is_multiple_of(report_every) || bytes_done >= target_bytes {
            let (mb_s, iops) =
                compute_rates(bytes_done, ops_done, phase_started.elapsed().as_secs_f64());
            on_progress(BenchmarkProgressEvent {
                phase,
                percent: span.at(bytes_done as f64 / target_bytes as f64),
                current_mb_per_sec: mb_s,
                current_iops: iops,
            });
        }
    }

    if is_write {
        block_dev.sync_all()?;
    }

    Ok(PhaseOutcome::Done(build_metric(
        bytes_done,
        ops_done,
        phase_started.elapsed(),
        &mut latencies_us,
    )))
}

#[allow(clippy::too_many_arguments)]
fn run_rand4k_phase<D: BlockDevice, F: FnMut(BenchmarkProgressEvent)>(
    block_dev: &mut D,
    usable_device_bytes: u64,
    sector_size: u32,
    ops: u32,
    is_write: bool,
    phase: BenchmarkPhase,
    span: PhaseSpan,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<PhaseOutcome, String> {
    let sector_u64 = u64::from(sector_size);
    let sector_usize = sector_size as usize;
    let target_block = RAND_BLOCK_BYTES.max(sector_u64);
    let block_bytes = if usable_device_bytes >= target_block {
        target_block
    } else {
        usable_device_bytes
    };
    let num_slots = (usable_device_bytes / block_bytes).max(1);

    let mut buf = AlignedBuf::new(block_bytes as usize, sector_usize)?;
    if is_write {
        fill_prng_bytes(buf.as_mut_slice(), RAND_WRITE_PAYLOAD_SEED);
    }

    let total_ops = u64::from(ops);
    let report_every = (total_ops / 50).max(1);
    let mut rng_state = if is_write {
        RAND_WRITE_LBA_SEED
    } else {
        RAND_READ_LBA_SEED
    };
    let mut latencies_us = Vec::with_capacity(ops as usize);
    let mut bytes_done = 0u64;
    let mut ops_done = 0u64;

    let phase_started = Instant::now();

    for op_idx in 0..total_ops {
        if cancel.load(Ordering::SeqCst) {
            let pct = span.at(op_idx as f64 / total_ops as f64);
            return Ok(PhaseOutcome::Cancelled { percent: pct });
        }

        let slot = splitmix64(&mut rng_state) % num_slots;
        let offset = slot * block_bytes;

        let op_started = Instant::now();
        if is_write {
            block_dev.write_at(offset, buf.as_slice())?;
        } else {
            block_dev.read_at(offset, buf.as_mut_slice())?;
        }
        let op_us = op_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;

        latencies_us.push(op_us);
        bytes_done += block_bytes;
        ops_done += 1;

        if ops_done.is_multiple_of(report_every) || ops_done == total_ops {
            let (mb_s, iops) =
                compute_rates(bytes_done, ops_done, phase_started.elapsed().as_secs_f64());
            on_progress(BenchmarkProgressEvent {
                phase,
                percent: span.at(ops_done as f64 / total_ops as f64),
                current_mb_per_sec: mb_s,
                current_iops: iops,
            });
        }
    }

    if is_write {
        block_dev.sync_all()?;
    }

    Ok(PhaseOutcome::Done(build_metric(
        bytes_done,
        ops_done,
        phase_started.elapsed(),
        &mut latencies_us,
    )))
}

#[allow(clippy::too_many_arguments)]
fn build_cancelled_report<F: FnMut(BenchmarkProgressEvent)>(
    device_meta: &StorageDevice,
    include_writes: bool,
    seq1m_read: Option<BenchmarkMetric>,
    seq1m_write: Option<BenchmarkMetric>,
    rand4k_read: Option<BenchmarkMetric>,
    rand4k_write: Option<BenchmarkMetric>,
    percent: f64,
    started: Instant,
    on_progress: &mut F,
) -> BenchmarkReport {
    on_progress(BenchmarkProgressEvent {
        phase: BenchmarkPhase::Cancelled,
        percent,
        current_mb_per_sec: 0.0,
        current_iops: 0.0,
    });

    BenchmarkReport {
        device_id: device_meta.id.clone(),
        include_writes,
        seq1m_read,
        seq1m_write,
        rand4k_read,
        rand4k_write,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled: true,
        summary: format!("Speed benchmark cancelled on '{}'.", device_meta.name),
    }
}

fn format_summary(
    device_meta: &StorageDevice,
    seq1m_read: Option<&BenchmarkMetric>,
    seq1m_write: Option<&BenchmarkMetric>,
    rand4k_read: Option<&BenchmarkMetric>,
    rand4k_write: Option<&BenchmarkMetric>,
) -> String {
    let mut parts = Vec::new();
    if let Some(m) = seq1m_read {
        parts.push(format!("Seq1M Read: {:.1} MB/s", m.throughput_mb_per_sec));
    }
    if let Some(m) = seq1m_write {
        parts.push(format!("Seq1M Write: {:.1} MB/s", m.throughput_mb_per_sec));
    }
    if let Some(m) = rand4k_read {
        parts.push(format!("Rand4K Read: {:.0} IOPS", m.iops));
    }
    if let Some(m) = rand4k_write {
        parts.push(format!("Rand4K Write: {:.0} IOPS", m.iops));
    }
    if parts.is_empty() {
        format!("Benchmark complete on '{}'.", device_meta.name)
    } else {
        format!(
            "Benchmark complete on '{}' ({}).",
            device_meta.name,
            parts.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};

    const ONE_MIB: u64 = 1024 * 1024;

    fn test_device(reported_bytes: u64, is_system_disk: bool) -> StorageDevice {
        StorageDevice {
            id: if is_system_disk {
                r"\\.\PhysicalDrive0".into()
            } else {
                r"\\.\PhysicalDrive1".into()
            },
            name: if is_system_disk {
                "System NVMe".into()
            } else {
                "Test USB Flash".into()
            },
            bus_type: if is_system_disk {
                "NVMe".into()
            } else {
                "USB".into()
            },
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
    fn read_only_benchmark_succeeds_on_system_disk_with_zero_writes() {
        let sys_disk = test_device(4 * ONE_MIB, true);
        let mut dev = SimBlockDevice::new(4 * ONE_MIB, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();

        let report = run_benchmark(
            &sys_disk,
            &mut dev,
            BenchmarkConfig {
                include_writes: false,
                seq_test_bytes: 2 * ONE_MIB,
                rand4k_ops: 32,
            },
            &cancel,
            |evt| events.push(evt),
        )
        .unwrap();

        assert!(!report.cancelled);
        assert!(!report.include_writes);
        assert_eq!(dev.write_count, 0);
        assert_eq!(dev.sync_count, 0);
        assert!(dev.read_count > 0);
        assert!(report.seq1m_read.is_some());
        assert!(report.seq1m_write.is_none());
        assert!(report.rand4k_read.is_some());
        assert!(report.rand4k_write.is_none());
        assert_eq!(
            events.last().map(|e| e.phase),
            Some(BenchmarkPhase::Complete)
        );
    }

    #[test]
    fn write_benchmark_refused_on_system_disk_with_zero_writes() {
        let sys_disk = test_device(4 * ONE_MIB, true);
        let mut dev = SimBlockDevice::new(4 * ONE_MIB, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);

        let err = run_benchmark(
            &sys_disk,
            &mut dev,
            BenchmarkConfig {
                include_writes: true,
                seq_test_bytes: 2 * ONE_MIB,
                rand4k_ops: 32,
            },
            &cancel,
            |_| {},
        )
        .unwrap_err();

        assert!(err.contains("Refusing destructive operation"));
        assert_eq!(dev.write_count, 0);
        assert_eq!(dev.read_count, 0);
    }

    #[test]
    fn read_write_benchmark_succeeds_on_non_system_disk_and_orders_percentiles() {
        let usb = test_device(4 * ONE_MIB, false);
        let mut dev = SimBlockDevice::new(4 * ONE_MIB, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();

        let report = run_benchmark(
            &usb,
            &mut dev,
            BenchmarkConfig {
                include_writes: true,
                seq_test_bytes: 2 * ONE_MIB,
                rand4k_ops: 64,
            },
            &cancel,
            |evt| events.push(evt),
        )
        .unwrap();

        assert!(!report.cancelled);
        assert!(report.include_writes);
        assert!(dev.write_count > 0);
        assert!(dev.read_count > 0);
        assert_eq!(dev.sync_count, 2);

        let metrics = [
            report.seq1m_read.as_ref().unwrap(),
            report.seq1m_write.as_ref().unwrap(),
            report.rand4k_read.as_ref().unwrap(),
            report.rand4k_write.as_ref().unwrap(),
        ];
        for metric in metrics {
            assert!(metric.ops_completed > 0);
            assert!(metric.bytes_transferred > 0);
            assert!(metric.latency_p50_ms <= metric.latency_p95_ms);
            assert!(metric.latency_p95_ms <= metric.latency_p99_ms);
        }

        assert_eq!(
            report.seq1m_read.as_ref().unwrap().bytes_transferred,
            2 * ONE_MIB
        );
        assert_eq!(
            report.seq1m_write.as_ref().unwrap().bytes_transferred,
            2 * ONE_MIB
        );
        assert_eq!(report.rand4k_read.as_ref().unwrap().ops_completed, 64);
        assert_eq!(report.rand4k_write.as_ref().unwrap().ops_completed, 64);
        assert_eq!(
            events.last().map(|e| e.phase),
            Some(BenchmarkPhase::Complete)
        );
    }

    #[test]
    fn percentile_ms_computes_nearest_rank_on_known_array() {
        let mut samples = vec![100_u64, 500, 200, 900, 300, 700, 400, 800, 600, 1000];
        samples.sort_unstable();
        // 10 items: 100..=1000
        // p50 -> rank ceil(0.50 * 10) = 5 -> 500 us = 0.5 ms
        // p95 -> rank ceil(0.95 * 10) = 10 -> 1000 us = 1.0 ms
        // p99 -> rank ceil(0.99 * 10) = 10 -> 1000 us = 1.0 ms
        assert!((percentile_ms(&samples, 50) - 0.5).abs() < f64::EPSILON);
        assert!((percentile_ms(&samples, 95) - 1.0).abs() < f64::EPSILON);
        assert!((percentile_ms(&samples, 99) - 1.0).abs() < f64::EPSILON);

        let hundred: Vec<u64> = (1..=100).map(|v| v * 10).collect();
        assert!((percentile_ms(&hundred, 50) - 0.5).abs() < f64::EPSILON);
        assert!((percentile_ms(&hundred, 95) - 0.95).abs() < f64::EPSILON);
        assert!((percentile_ms(&hundred, 99) - 0.99).abs() < f64::EPSILON);

        assert_eq!(percentile_ms(&[], 50), 0.0);
    }

    #[test]
    fn preset_cancellation_flag_returns_cancelled_cleanly_without_writes() {
        let usb = test_device(4 * ONE_MIB, false);
        let mut dev = SimBlockDevice::new(4 * ONE_MIB, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(true);
        let mut events = Vec::new();

        let report = run_benchmark(
            &usb,
            &mut dev,
            BenchmarkConfig {
                include_writes: true,
                seq_test_bytes: 2 * ONE_MIB,
                rand4k_ops: 32,
            },
            &cancel,
            |evt| events.push(evt),
        )
        .unwrap();

        assert!(report.cancelled);
        assert_eq!(dev.write_count, 0);
        assert_eq!(dev.read_count, 0);
        assert!(report.seq1m_read.is_none());
        assert!(report.seq1m_write.is_none());
        assert!(report.rand4k_read.is_none());
        assert!(report.rand4k_write.is_none());
        assert_eq!(
            events.last().map(|e| e.phase),
            Some(BenchmarkPhase::Cancelled)
        );
    }

    #[test]
    fn serde_uses_camel_case_for_config_progress_and_report() {
        let cfg_json = r#"{"includeWrites":true,"seqTestBytes":1048576,"rand4kOps":128}"#;
        let cfg: BenchmarkConfig = serde_json::from_str(cfg_json).unwrap();
        assert_eq!(
            cfg,
            BenchmarkConfig {
                include_writes: true,
                seq_test_bytes: 1_048_576,
                rand4k_ops: 128,
            }
        );

        let evt = BenchmarkProgressEvent {
            phase: BenchmarkPhase::Seq1mWrite,
            percent: 42.5,
            current_mb_per_sec: 120.0,
            current_iops: 120.0,
        };
        let evt_val = serde_json::to_value(&evt).unwrap();
        assert_eq!(evt_val["phase"], "seq1mWrite");
        assert_eq!(evt_val["percent"], 42.5);
        assert_eq!(evt_val["currentMbPerSec"], 120.0);
        assert_eq!(evt_val["currentIops"], 120.0);

        let metric = BenchmarkMetric {
            throughput_mb_per_sec: 250.5,
            iops: 64_128.0,
            latency_p50_ms: 0.12,
            latency_p95_ms: 0.34,
            latency_p99_ms: 0.56,
            bytes_transferred: 2_097_152,
            ops_completed: 2,
            elapsed_ms: 8,
        };
        let report = BenchmarkReport {
            device_id: r"\\.\PhysicalDrive1".into(),
            include_writes: false,
            seq1m_read: Some(metric),
            seq1m_write: None,
            rand4k_read: None,
            rand4k_write: None,
            elapsed_ms: 10,
            cancelled: false,
            summary: "ok".into(),
        };
        let rep_val = serde_json::to_value(&report).unwrap();
        assert_eq!(rep_val["deviceId"], r"\\.\PhysicalDrive1");
        assert_eq!(rep_val["includeWrites"], false);
        assert_eq!(rep_val["elapsedMs"], 10);
        assert_eq!(rep_val["cancelled"], false);
        assert_eq!(rep_val["seq1mRead"]["throughputMbPerSec"], 250.5);
        assert_eq!(rep_val["seq1mRead"]["latencyP50Ms"], 0.12);
        assert_eq!(rep_val["seq1mRead"]["latencyP95Ms"], 0.34);
        assert_eq!(rep_val["seq1mRead"]["latencyP99Ms"], 0.56);
        assert_eq!(rep_val["seq1mRead"]["bytesTransferred"], 2_097_152);
        assert_eq!(rep_val["seq1mRead"]["opsCompleted"], 2);
        assert_eq!(rep_val["seq1mRead"]["elapsedMs"], 8);
        assert!(rep_val["seq1mWrite"].is_null());
        assert!(rep_val["rand4kRead"].is_null());
        assert!(rep_val["rand4kWrite"].is_null());
    }
}
