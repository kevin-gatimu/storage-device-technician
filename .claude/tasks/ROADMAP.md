# Roadmap — Storage Device Technician

Ordered implementation milestones for Neon-orchestrated worker slices:

1. **01-device-discovery:** Cross-platform physical/removable storage enumeration (`windows`, `linux`, `macos`) with accurate `is_system_disk` detection, bus type, sector size, and mount points.
2. **02-fake-capacity-verify:** Fast binary-search probe + full unbuffered deterministic PRNG/hash write-and-read surface verification with streaming `Channel` progress and live sector heatmap.
3. **03-speed-benchmark:** Direct unbuffered Sequential (1 MiB Q8T1/Q1T1) and Random 4K (Q32T1/Q1T1) benchmark reporting MB/s, IOPS, and p50/p95/p99 latency.
4. **04-format-and-partition:** OS-native formatting (FAT32 >32 GB, exFAT, NTFS, ext4), Windows **WSL 2 Linux Filesystem Bridge** (`wsl --mount --bare`, `mkfs.ext4`/`btrfs`/`xfs`, `e2fsck`, RAII `WslAttachedDisk` detach guard, runtime WSL 2 detection in `PlatformCapabilities`), and GPT/MBR partition inspection, creation, resizing, and 4K alignment checks.
5. **05-backup-and-restore:** Streaming raw `.img` backup/restore with zstd compression, BLAKE3/SHA-256 verification, and cancellation support.
6. **06-wipe-and-soft-clean:** Irreversible zero/random/NIST wipe plus reversible soft-clean (persists verified MBR/GPT + boot-sector backup before clearing metadata).
7. **07-deleted-file-recovery:** Signature carving (JPEG, PNG, PDF, ZIP, MP4, DOCX) and NTFS/FAT metadata recovery with strict target-drive separation guard.
8. **08-smart-and-usb-inspector:** S.M.A.R.T. / NVMe health telemetry, wear level, temperature, and USB VID/PID controller inspection.
12. **12-safety-hardening:** Disk identity revalidation, partition guard and locking gaps, no-overwrite recovery output, and per-job cancellation.
13. **13-technician-usability:** File pickers, automatic device detection, exportable reports, and clearer convert wording.
14. **14-recovery-and-maintenance:** NTFS/FAT metadata recovery, UI tests, component split, CSP, and changelog.
