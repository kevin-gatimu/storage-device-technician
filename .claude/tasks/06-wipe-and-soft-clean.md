Base: origin/main

# 06-wipe-and-soft-clean - Irreversible secure wipe and reversible soft-clean

## Acceptance Criteria

- [x] **AC1** Pure-Rust wipe & soft-clean engine (`src-tauri/src/storage/wipe/mod.rs`) supporting `zeroFill`, `randomFill`, `nistClear`, and reversible `softClean` + `restore_soft_clean` (zero new crates, zero `unsafe`).
- [x] **AC2** Every destructive wipe/restore path enforces `assert_destructive_allowed`; `softClean` persists and `sync_all()`-flushes a SHA-256-verified backup bundle of the head (1 MiB) and tail (1 MiB) metadata regions BEFORE zeroing them.
- [x] **AC3** Tauri commands (`start_wipe_device`, `restore_soft_clean`, `cancel_wipe_operation`) stream `WipeProgressEvent` via `Channel` with `AtomicBool` cancellation.
- [x] **AC4** React `WipePanel.tsx` integrated in `App.tsx` (`activeTool === "wipe"`) with mode selector, backup file path for Soft Clean + Restore Soft Clean action, live progress/Cancel, and Armed confirmation.
- [x] **AC5** Unit tests cover `zeroFill`, `randomFill`, `nistClear`, `softClean` + `restore_soft_clean` byte-for-byte round-trip, backup-before-wipe invariant, tampered backup SHA-256 rejection, system-disk refusal, and cancellation; all checks pass.
