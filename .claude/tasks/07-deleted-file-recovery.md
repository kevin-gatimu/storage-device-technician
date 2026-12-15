Base: origin/main

# 07-deleted-file-recovery - Raw signature carving and safe separate-target file recovery

## Acceptance Criteria

- [x] **AC1** Pure-Rust streaming signature carver (`src-tauri/src/storage/recovery/mod.rs`) scanning `BlockDevice` read-only for `jpeg`, `png`, `pdf`, `zip`, `mp4`, and `sqlite` signatures with bounded memory (zero new crates, zero `unsafe`).
- [x] **AC2** File extraction (`recover_carved_files`) strictly refuses writing recovered files onto any mount point of the source device (`path_is_on_device_mounts`).
- [x] **AC3** Tauri commands (`scan_deleted_files`, `recover_carved_files`, `cancel_recovery_operation`) stream `RecoveryProgressEvent` via `Channel` with `AtomicBool` cancellation.
- [x] **AC4** React `RecoveryPanel.tsx` integrated into `App.tsx` (`activeTool === "recovery"`) with file-type checkboxes, Scan/Cancel, selectable carved-file table, separate target directory input, and Recover Selected button.
- [x] **AC5** Unit tests cover carving JPEG/PNG/PDF/ZIP from simulated raw disk, extracting recovered files byte-for-byte to a temp dir, refusing same-drive output dir, cancellation, and camelCase serde output; all checks pass.
