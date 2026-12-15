Base: origin/main

# 10-advanced-partition-manager - Full Partition Manager suite & interactive UI

## Acceptance Criteria

- [x] **AC1** Extended `PartitionTableInfo` & `PartitionEntry` include unallocated space calculation, optional volume/drive-letter/BitLocker metadata, and `compute_smart_space_plan` recommendations (pure Rust, zero new crates, zero `unsafe`).
- [x] **AC2** Implements cross-platform (Windows-full + Linux/macOS clean dispatch) partition operations in `src-tauri/src/storage/partition/ops.rs`: `create_partition`, `delete_partition`, `resize_partition` (extend/shrink), `merge_partitions`, `quick_partition_disk`, `update_partition_metadata` (letter/label/hide/unhide), `check_partition_filesystem`, `convert_partition_or_disk` (MBR↔GPT, Rebuild MBR, FAT32→NTFS), `manage_bitlocker` (status/disable), and streaming `clone_disk_or_partition` (disk/OS migration).
- [x] **AC3** Strict safety guardrails: all destructive operations enforce `assert_destructive_allowed`, all labels/drive letters are sanitized against injection, and cloning refuses cloning onto the source disk or a system disk.
- [x] **AC4** Upgraded interactive `PartitionPanel.tsx` + `App.css` features a clickable visual disk map (partitions + unallocated space), interactive Resize/Extend/Shrink range slider, contextual action toolbar, and clean inline drawers for Create, Quick Partition, Merge, Letter/Label/Hide, Check FS, Convert/Rebuild MBR, Clone/Migrate Disk, BitLocker, and 1-Click Smart Space Adjustment.
- [x] **AC5** Unit tests cover smart-space calculation, all validators (quick partition count, resize bounds, merge adjacency, drive letter/label sanitization, system-disk refusal on destructive ops, clone source==target refusal), and camelCase serde; all quality checks pass.
