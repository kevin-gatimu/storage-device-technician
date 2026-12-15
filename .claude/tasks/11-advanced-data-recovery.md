Base: origin/main

# 11-advanced-data-recovery - Data Recovery Wizard, Preview, Recycle Bin, Lost Partitions & File Repair

## Acceptance Criteria

- [x] **AC1** Expanded multi-category signature carver (`photo`, `video`, `audio`, `document`, `archive`, `database` — 18+ formats including `jpeg`, `png`, `gif`, `webp`, `bmp`, `tiff`, `mp4`, `mov`, `avi`, `mkv`, `mp3`, `wav`, `flac`, `pdf`, `docx`, `xlsx`, `pptx`, `zip`, `7z`, `rar`, `sqlite`) with `category` on `RecoverableFile`.
- [x] **AC2** Recycle Bin / Trash recovery (`scan_recycle_bin`, `restore_recycle_bin_items`) parsing Windows `$I`/`$R` v1 & v2 metadata, Linux `.trashinfo`, and macOS `.Trash`; plus Lost Partition Scanner (`scan_lost_partitions`) detecting orphaned NTFS, FAT32, exFAT, and ext4 boot/superblock signatures.
- [x] **AC3** Inline `preview_carved_file` (base64 image preview, text snippet, hex header dump — pure Rust, zero new crates) and non-destructive Corrupted File Repair (`repair_corrupted_file` for JPEG/PNG/GIF photos, MP4/MOV videos, and PDF/ZIP/OOXML documents).
- [x] **AC4** Upgraded `RecoveryPanel.tsx` + `App.css` with a 3-step Data Recovery Wizard (Location/Scenario cards, Deep Scan + Category filter + Search + Inline Preview modal/pane, Safe Separate-Target Recovery) plus dedicated **Recycle Bin**, **Lost Partitions**, and **File Repair Studio** tabs.
- [x] **AC5** Unit tests cover expanded carving, Windows `$I` v1/v2 parsing, lost NTFS/FAT32/exFAT/ext4 boot sector detection, pure-Rust base64 preview, JPEG/PNG/PDF/MP4 repair, and camelCase serde; all quality checks pass.
