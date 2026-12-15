Base: origin/main

# 04-format-and-partition - Format device, GPT/MBR partition manager, and Windows WSL 2 Linux FS bridge

## Acceptance Criteria

- [x] **AC1** Pure-Rust MBR and GPT partition table parser (`src-tauri/src/storage/partition/mod.rs`) reads LBA 0 and GPT headers/entries via `BlockDevice` (zero new crates, zero `unsafe`), reporting partition scheme (`gpt`/`mbr`/`raw`), partition entries, and 4K/1 MiB alignment checks.
- [x] **AC2** Windows WSL 2 Linux Filesystem Bridge (`src-tauri/src/storage/wsl.rs`) detects WSL 2 + Linux `mkfs.*` tools at runtime (exposed in `PlatformCapabilities` as `wsl2Available` and `supportedFilesystems`), enforces `assert_destructive_allowed` before `wsl --mount --bare`, and guarantees `wsl --unmount` via an RAII `Drop` guard.
- [x] **AC3** Cross-platform `format_storage_device`, `inspect_partition_table`, and `initialize_partition_table` Tauri commands validate volume labels against injection, guard all destructive actions with `assert_destructive_allowed`, and route Windows `ext4`/`btrfs`/`xfs` requests through the WSL 2 bridge.
- [x] **AC4** React UI (`src/components/FormatPanel.tsx`, `src/components/PartitionPanel.tsx`, `src/App.tsx`, `src/App.css`) wires format (with WSL 2 badges and Armed confirmation) and partition inspection/initialization (with visual partition map bar and 4K/1 MiB alignment badges) with zero new npm dependencies.
- [x] **AC5** Unit tests cover MBR/GPT/RAW parsing, 4K alignment checks, volume label sanitization, WSL 2 status/tool parsing, system-disk refusal on format & partition init, and camelCase serde output; all quality checks pass.

## Worker Slices

- **Slice A (`implementer` / `flash`):** `src-tauri/src/storage/wsl.rs`, `src-tauri/src/storage/partition/mod.rs`, `src-tauri/src/storage/format/mod.rs`, `src-tauri/src/storage/mod.rs`, `src-tauri/src/lib.rs` (+ unit tests).
- **Slice B (`implementer` / `flash`):** `src/components/FormatPanel.tsx`, `src/components/PartitionPanel.tsx`, `src/App.tsx`, `src/App.css`.
- **Verification & Review (Neon):** Combined checks + diff review against `blocking-violations.md`.
