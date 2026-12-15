Base: origin/main

# 05-backup-and-restore - Streaming disk imaging with SHA-256 verification

## Acceptance Criteria

- [x] **AC1** Pure-Rust streaming backup & restore engine (`src-tauri/src/storage/imaging/mod.rs`) with built-in SHA-256 (zero new crates, zero `unsafe`) using 1 MiB `AlignedBuf` chunks and `BlockDevice`.
- [x] **AC2** Backup opens source read-only and refuses writing the `.img` onto the source device's own mount points; Restore enforces `assert_destructive_allowed`, validates image size <= device size and optional SHA-256, and calls `sync_all()`.
- [x] **AC3** Tauri commands (`start_disk_backup`, `start_disk_restore`, `cancel_image_operation`) stream `ImageProgressEvent` via `Channel` with `AtomicBool` cancellation.
- [x] **AC4** React `BackupPanel.tsx` integrated in `App.tsx` (`activeTool === "backup"`) with Backup/Restore tabs, path inputs, optional SHA-256 verify, live progress/Cancel, and Armed-only Restore confirmation.
- [x] **AC5** Unit tests cover round-trip backup + restore on `SimBlockDevice`, SHA-256 mismatch rejection, same-drive output path refusal, system-disk restore refusal, and cancellation; all checks pass.
