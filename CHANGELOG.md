# Changelog

All notable changes to **Storage Device Technician** are documented in this file.

## [0.1.5] - 2026-12-22

### Added
- Deleted files on NTFS, FAT32 and exFAT can be found by name, with their original folders. Searching by content remains for formatted or damaged disks, and now also finds HEIC and M4A.
- Recovering files shows progress, can be cancelled, and lists every file that could not be saved.
- Time remaining on long tasks, progress on the taskbar button, and a taskbar signal when a task ends.
- Eject for USB and removable disks.
- A warning before closing the window while a task is running.
- A notice when the app is running without administrator access.
- New application icon.
- Formatting shows a progress bar. A full format also shows the percentage, speed and time left.

### Changed
- Redesigned interface: buttons, choices and information now look different from each other, tools are grouped by purpose, and headings use plain words.
- The computer no longer goes to sleep while a task is running.
- The window runs with a restrictive content security policy.
- The window opens maximized and the tools use its full width. Text and controls are larger on very wide windows, such as a 4K monitor.
- All sizes are shown in KB, MB, GB and TB.

### Fixed
- Recovered photos, videos, music and documents are no longer cut short at the first end marker or a fixed size.
- One bad sector no longer ends a recovery scan or a disk image backup. Unreadable parts are filled with zeros and reported.
- One file that fails to save no longer ends the whole recovery.
- A recovery scan that stops at its result limit now says so.
- Checking for WSL can no longer freeze the window at startup.
- Formatting a USB drive no longer fails with "The disk has already been initialized". The same fix covers quick partitioning, changing the partition style and creating a bootable disk.

## [0.1.4]

### Fixed
- The sector health map fills in live during the write pass.

## [0.1.3]

### Added
- Tasks on different disks can run at the same time, with one task per disk.

## [0.1.2]

### Fixed
- Windows builds ask for administrator access, which direct disk access needs.

## [0.1.1]

### Changed
- Build, signing and continuous integration fixes.

## [0.1.0] - 2026-12-15

### Added
- **Cross-Platform Device Discovery:** Physical & removable drive enumeration on Windows, Linux, and macOS with automatic system/boot disk protection.
- **Fake Capacity & Surface Verify:** Fast binary-search probe and full unbuffered write/read verification with live sector health heatmap and Windows volume lock/dismount (`FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME`).
- **Read / Write Speed Benchmark:** Direct unbuffered Sequential 1 MiB & Random 4 KiB throughput, IOPS, and `p50/p95/p99` latency percentiles (with safe Read-Only mode on system disks).
- **Format Device & Windows WSL 2 Linux FS Bridge:** FAT32, exFAT, NTFS, plus `ext4`, `btrfs`, and `xfs` (bridged via WSL 2 on Windows with RAII unmount guard).
- **Partition Master Suite:** Interactive clickable visual disk map, 1-click Smart Space Adjustment, Resize/Extend/Shrink slider, Create/Delete/Merge, Quick Partition (1–8), Drive Letter/Label/Hide, Check/Repair FS, Convert MBR↔GPT / Rebuild MBR / FAT32→NTFS, Windows BitLocker status/disable, and Disk Clone / OS Migration.
- **Backup & Restore:** Recursive **Files & Folders** backup/restore with SHA-256 `manifest.json` + **Raw Disk Image (`.img`)** streaming backup/restore.
- **Data Recovery Wizard & File Repair Studio:** 21-format categorized deep signature carver, inline base64/text/hex preview before recovery, Windows `$Recycle.Bin` / Linux / macOS Trash recovery, Lost Partition scanner (NTFS/FAT32/exFAT/ext4), and non-destructive Photo/Video/Document repair.
- **Low-Level Wipe & Reversible Soft Clean:** Zero Fill, Random Fill, NIST 800-88 Clear, and reversible Soft Clean (verified head/tail metadata backup + restore).
- **S.M.A.R.T. & USB Controller Inspector:** Drive health, temperature, wear level, power-on hours, error counters, and USB VID/PID inspection.
- **Bootable Windows Disk:** Windows To Go (live OS via `dism` + `bcdboot`) and Bootable Windows Installer (UEFI GPT / BIOS MBR) for USB flash, SSD, and HDD.
- **Upgrades & Auto-Updater:** In-place NSIS/MSI upgrade support, one-command version bumper (`pnpm run bundle:upgrade`), in-app signed auto-updater (`tauri-plugin-updater`), and GitHub Releases workflow.
