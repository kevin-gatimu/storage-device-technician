Base: origin/main

# 08-smart-and-usb-inspector - Cross-platform S.M.A.R.T. health & USB controller inspector

## Acceptance Criteria

- [x] **AC1** Cross-platform health & USB inspector (`src-tauri/src/storage/health/mod.rs`) supporting `smartctl -a -j` parsing plus native Windows (`Get-StorageReliabilityCounter` + `Get-Disk` + PnP USB VID/PID), Linux, and macOS fallbacks (zero new crates, zero `unsafe`).
- [x] **AC2** Pure parsers for `smartctl -a -j` JSON and Windows reliability/PnP JSON are compiled unconditionally and covered by unit tests (healthy NVMe, warning high temp / wear, critical reallocated/read errors, USB VID/PID extraction, malformed/empty fallback).
- [x] **AC3** Tauri command `inspect_device_health(device: StorageDevice) -> Result<DeviceHealthReport, String>` wired in `src-tauri/src/lib.rs` (read-only, safe on any device including system disks).
- [x] **AC4** React `HealthPanel.tsx` integrated into `App.tsx` (`activeTool === "health"`) displaying overall health badge, temperature, wear level bar, power-on hours, error counters, S.M.A.R.T. attributes table, and USB controller VID/PID/serial panel.
- [x] **AC5** All quality checks (`tsc`, `vite build`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`) pass with zero new dependencies.
