# Storage Device Technician

Fast, ultra-lightweight cross-platform desktop utility built with **Tauri v2**, **Rust**, and **React** for diagnosing, verifying, benchmarking, formatting, partitioning, imaging, wiping, and recovering storage devices.

## Capabilities

- **Cross-Platform Device Discovery:** Enumerates physical and removable disks on Windows, Linux, and macOS with automatic system/boot disk protection.
- **Fake Capacity & Surface Verify:** Fast binary-search probe and full unbuffered write/read verification (H2testw / f3probe style) with live sector health heatmap.
- **Read / Write Speed Benchmark:** Direct unbuffered Sequential 1 MiB and Random 4 KiB throughput, IOPS, and p50/p95/p99 latency percentiles (with safe Read-Only mode for system disks).
- **Format Device (+ Windows WSL 2 Linux FS Bridge):** FAT32, exFAT, NTFS, plus `ext4`, `btrfs`, and `xfs` (automatically bridged via WSL 2 on Windows with guaranteed RAII unmount).
- **Partition Manager (Partition Master Suite):** Interactive clickable visual disk map (partitions + used space + unallocated space), 1-click Smart Space Adjustment, Resize/Extend/Shrink slider, Create/Delete/Merge partitions, Quick Partition (1–8 partitions), Drive Letter/Label/Hide, Check/Repair FS, Convert MBR↔GPT / Rebuild MBR / FAT32→NTFS, Windows BitLocker status/disable, and streaming Disk Clone / OS Migration.
- **Backup & Restore:** Both **Files & Folders** (all files, nested & empty folders, SHA-256 `manifest.json`) and **Raw Disk Image (`.img`)** streaming backup/restore with SHA-256 verification.
- **Data Recovery Wizard & File Repair Studio:** Deleted-file search by name and folder on NTFS, FAT32 and exFAT, 23-format search by content (`photo`, `video`, `audio`, `document`, `archive`, `database`), inline base64/text/hex preview before recovery, Windows `$Recycle.Bin` / Linux / macOS Trash recovery, Lost Partition scanner (NTFS/FAT32/exFAT/ext4), and non-destructive Photo/Video/Document Repair (`jpeg`, `png`, `gif`, `mp4`, `mov`, `pdf`, `zip`, `docx`, `xlsx`, `pptx`).
- **Low-Level Wipe & Reversible Soft Clean:** Irreversible Zero Fill, Random Fill, and NIST 800-88 Clear, plus reversible Soft Clean (persists and flushes a SHA-256-verified MBR/GPT + boot-sector backup bundle before wiping).
- **S.M.A.R.T. & USB Controller Inspector:** Drive health, temperature, wear level, power-on hours, error counters, and USB VID/PID inspection.
- **Bootable Windows Disk (USB / SSD / HDD):** Creates **Windows To Go** (live bootable Windows OS via `dism` + `bcdboot` + portable OS flag) or a **Bootable Windows Installer** (UEFI GPT / Legacy BIOS MBR, supporting >4 GiB `install.wim`).

## Development

```bash
pnpm install
pnpm tauri dev
```

## Quality Checks

```bash
pnpm run typecheck && pnpm run build
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
```

## Architecture & Agent Workflow

See [AGENTS.md](./AGENTS.md) and [.claude/skills/task/SKILL.md](./.claude/skills/task/SKILL.md) for the Neon-orchestrated multi-model workflow and safety rules.
