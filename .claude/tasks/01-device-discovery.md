Base: origin/main

# 01-device-discovery - Cross-platform storage device enumeration

## Acceptance Criteria

- [x] **AC1** Cross-platform device discovery under `src-tauri/src/storage/discovery/` (`mod.rs`, `windows.rs`, `linux.rs`, `macos.rs`) isolates OS logic behind `#[cfg(target_os = "...")]`, adds zero unnecessary crates, and returns connected physical/removable storage devices via the `list_storage_devices` Tauri command.
- [x] **AC2** Accurate `is_system_disk` detection across Windows, Linux, and macOS so the boot/OS disk is always flagged and rejected by `storage::assert_destructive_allowed`.
- [x] **AC3** Pure parser functions for Windows, Linux, and macOS outputs are covered by unit tests (system disk, removable USB, multi-partition mounts, empty/malformed input) and pass `cargo test`.
- [x] **AC4** React UI (`src/App.tsx`, `src/App.css`) displays discovered devices with a Refresh button, loading/error states, human-readable size, bus type, mount points, removable/system badges, and device selection (blocking destructive selection on system disks).
- [x] **AC5** All quality checks pass (`pnpm run typecheck`, `pnpm run build`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`) with `[profile.release]` size optimizations intact.

## Worker Slices

- **Slice A (`implementer` / `flash`):** `src-tauri/src/storage/discovery/` + `src-tauri/src/storage/mod.rs` + `src-tauri/src/lib.rs` (cross-platform enumeration + unit tests).
- **Slice B (`implementer` / `flash`):** `src/App.tsx` + `src/App.css` (device list, refresh, selection, system-disk shield).
- **Verification (`verifier` / `flash_lite`):** Quality checks + blocking-violations diff scan.
- **Review (Neon):** Inspect diff, apply trivial fixes or forward substantive fixes to workers, confirm AC.
