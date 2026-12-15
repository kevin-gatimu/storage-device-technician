Base: origin/main

# 03-speed-benchmark - Direct unbuffered read/write speed benchmark

## Acceptance Criteria

- [x] **AC1** Pure-Rust benchmark engine under `src-tauri/src/storage/benchmark/` reusing `AlignedBuf`, `BlockDevice`, and `OsBlockDevice` (adding a safe `OsBlockDevice::open_read_only` for read-only benchmarking without write permissions) with zero new crates.
- [x] **AC2** Measures Sequential 1 MiB (`seq1mRead`, optional `seq1mWrite`) and Random 4 KiB (`rand4kRead`, optional `rand4kWrite`), reporting MB/s, IOPS, and p50/p95/p99 latency in milliseconds, with strict `assert_destructive_allowed` guard whenever `includeWrites == true`.
- [x] **AC3** Streams `BenchmarkProgressEvent` via Tauri `Channel` and supports `AtomicBool` cancellation via `start_speed_benchmark` and `cancel_benchmark_operation` in `src-tauri/src/lib.rs`.
- [x] **AC4** React UI (`src/components/BenchmarkPanel.tsx`, integrated into `src/App.tsx` + `src/App.css`) provides Read-Only vs Read+Write mode (auto-locking system disks to Read-Only and requiring Armed target for Read+Write), test size presets, live progress/Cancel, and a CrystalDiskMark-style results table + CSS bar visualization with zero new npm deps.
- [x] **AC5** Unit tests cover read-only benchmark on system disk (`write_count == 0`), write benchmark refusal on system disk, full read+write benchmark on non-system disk, latency percentile ordering (`p50 <= p95 <= p99`), cancellation, and camelCase serde output; all quality checks pass.

## Worker Slices

- **Slice A (`implementer` / `flash`):** `src-tauri/src/storage/verify/device.rs` (`open_read_only` helper) + `src-tauri/src/storage/benchmark/` + `src-tauri/src/storage/mod.rs` + `src-tauri/src/lib.rs` (engine, commands, unit tests).
- **Slice B (`implementer` / `flash`):** `src/components/BenchmarkPanel.tsx` + `src/App.tsx` + `src/App.css` (benchmark UI + CSS bar chart).
- **Verification & Review (Neon):** Combined checks + diff review against `blocking-violations.md`.
