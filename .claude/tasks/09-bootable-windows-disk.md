Base: origin/main

# 09-bootable-windows-disk - Bootable Windows Installer & Windows To Go (USB / SSD / HDD)

## Acceptance Criteria

- [x] **AC1** Pure-Rust DISM WIM/ESD parser (`parse_dism_wim_info`), request validation (`.iso`/`.wim`/`.esd`, edition index >= 1, sanitized label, minimum disk size check, `assert_destructive_allowed`), and cross-platform `src-tauri/src/storage/bootable/mod.rs` with zero new crates and zero `unsafe`.
- [x] **AC2** Windows host implementation supports both **Windows To Go** (GPT 260 MiB FAT32 EFI + NTFS OS partition, `dism /Apply-Image`, `bcdboot /f ALL`, optional `PortableOperatingSystem=1` flag) and **Bootable Windows Installer** (dual FAT32 EFI + NTFS data partitions handling >4 GiB `install.wim`, ISO copy, `bootsect`/`bcdboot`), with guaranteed ISO dismount cleanup.
- [x] **AC3** Tauri commands (`inspect_windows_image`, `create_bootable_windows_disk`, `cancel_bootable_operation`) stream `BootableProgressEvent` via `Channel` with `AtomicBool` cancellation.
- [x] **AC4** React `BootablePanel.tsx` integrated into `App.tsx` (`activeTool === "bootable"`) with Windows To Go vs. Windows Installer mode cards, ISO/WIM/ESD inspector & edition dropdown, UEFI GPT / BIOS MBR selector, Armed non-system disk + confirmation guard, and live progress/Cancel.
- [x] **AC5** Unit tests cover `parse_dism_wim_info`, request validation (bad extension, shell-injection label, undersized disk, system disk refusal), Windows To Go vs. Installer partition plan generation, and camelCase serde; all quality checks pass.
