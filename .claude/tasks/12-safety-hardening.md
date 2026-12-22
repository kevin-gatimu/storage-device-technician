Base: origin/main

# 12-safety-hardening - Disk identity, guard gaps, recovery overwrite, precise cancel

## Acceptance Criteria

- [x] **AC1 Identity:** `StorageDevice` carries `stable_id: Option<String>` (`stableId`), built from serial / unique ID on Windows, Linux, and macOS. Blank or placeholder values become `None`.
- [x] **AC2 Revalidation:** Every command that targets a device rediscovers it in Rust inside the worker task, after taking the job lease and before opening or changing the disk. It fails if the disk is missing or its stable ID, size, sector size, or (when no stable ID) name/bus differ. The *fresh* device is used from then on, so `is_system_disk` and `mount_points` from the UI are never trusted.
- [x] **AC3 Guard gaps:** Rebuild MBR and FAT32→NTFS call `assert_destructive_allowed`, and refuse a drive letter that is not on the selected disk.
- [x] **AC4 Locking:** Filesystem check/repair, label/letter/hide, convert/rebuild, and BitLocker disable take the exclusive per-device job lock.
- [x] **AC5 Recovery output:** Carved-file and Recycle Bin restores never overwrite an existing file. Each carved extraction gets its own new subfolder, and the report returns that folder.
- [x] **AC6 Precise cancel:** Cancelling a job stops only that job, including folder backup/restore. Tool-wide cancel commands and their unused state are removed.
- [x] **AC7 Arming:** Armed state is bound to disk identity, not only `PhysicalDriveN`; a different disk under the same ID is disarmed and deselected.
- [x] **AC8 Tests:** Unit tests cover swap detection, system-status change, missing disk, letter ownership, no-overwrite, and cancel isolation. All quality checks pass, with no existing test weakened.

## Contract (Rust <-> UI)

- `StorageDevice.stableId: string | null`.
- These commands take a required `jobId: string` (UI: `crypto.randomUUID()` per run): `start_verify_device`, `start_speed_benchmark`, `clone_disk_or_partition`, `start_disk_backup`, `start_disk_restore`, `start_folder_backup`, `start_folder_restore`, `start_wipe_device`, `scan_deleted_files`, `scan_lost_partitions`, `create_bootable_windows_disk`.
- `cancel_job({ jobId }) -> boolean`; `false` means no such active job. A duplicate active ID or an empty ID is rejected at start.
- Removed: `cancel_verify_operation`, `cancel_benchmark_operation`, `cancel_image_operation`, `cancel_wipe_operation`, `cancel_recovery_operation`, `cancel_bootable_operation`.

## Slices

- [x] **A - Rust (`src-tauri/` only):** AC1-AC6, AC8.
- [x] **B - React (`src/` only):** AC6-AC7 and the contract, including `devMockTauri.ts`.
- [x] **Review:** Both diffs reviewed; fmt, clippy, 141 tests (Windows), typecheck, and build pass. Linux/macOS code is uncompiled until CI.

## Decision

The owner chose to keep partition resize allowed on the system disk (2026-12-22). `AGENTS.md` and `blocking-violations.md` record it as the only exception. Disk identity revalidation still applies to it.

## Hardware-only checks (owner)

- Swap two USB sticks on the same port and confirm that the second is not armed and a stale operation is refused.
- Run the ignored USB regression suite on a spare stick.
- Clone one spare disk to another from the app. The UI sent the wrong argument names before this change, so clone could never start.

## Known limits

- macOS often reports no UUID for a whole disk. Matching then falls back to name, bus, and size, so two identical sticks look the same.
- Clone locks the target disk but not the source.
