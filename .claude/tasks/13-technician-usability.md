Base: origin/main (after 12-safety-hardening)

# 13-technician-usability - File pickers, hotplug, reports, clearer convert

## Acceptance Criteria

- [x] **AC1** Every path field has a Browse button (open file, save file, or folder) using `tauri-plugin-dialog`; typing still works. The owner approved this dependency (2026-12-22).
- [x] **AC2** The device list updates within about 3 seconds of plugging or unplugging, without losing the selection or disrupting running jobs. Polling pauses while the window is hidden.
- [x] **AC3** Verify, health, benchmark, and wipe results export to JSON and self-contained HTML, with device identity, app version, timestamps, and outcome. A cancelled or failed run is clearly labelled and never reads as a pass.
- [x] **AC4** MBR/GPT convert is labelled "Erase and initialize as GPT/MBR" and requires explicit confirmation.
- [x] **AC5** Health view says when `smartctl` is missing and which data is therefore limited.

## Contract (Rust <-> UI)

- `get_device_change_token() -> string`: cheap fingerprint of attached disks (no PowerShell). The UI polls it about every 2 seconds and runs `list_storage_devices` only when it changes.
- `list_storage_devices` becomes async so discovery never blocks the window.
- `save_report({ path, contents }) -> void`: writes UTF-8 text; accepts only `.json` and `.html` paths.
- `DeviceHealthReport.smartctlAvailable: boolean`: whether `smartctl` could be started at all.

## Slices

- [x] **Setup (Neon):** dialog plugin installed, registered, and limited to the open and save permissions.
- [x] **A - Rust (`src-tauri/` only):** change token, async discovery, `save_report`, `smartctlAvailable`, tests.
- [x] **B - React (`src/` only):** Browse buttons, polling, report export, convert wording, health notice, dev mock.
- [x] **Review:** Both diffs reviewed; fmt, clippy, 153 tests (Windows), typecheck, and build pass. UI regression passed with simulated disks, and the desktop app was checked read-only without elevation. The real-USB suite has not been run.

## Known limits

- A card inserted into an already attached card reader may not change the token; Refresh still finds it.
- Windows drive letters are not in the token, so the UI refreshes once more about 3 seconds after a change. Later letter changes need Refresh.
- Swapping two same-model enclosures on one port between polls may go unnoticed. Destructive commands still revalidate the disk first.
- The real-USB suite now needs `SDT_TEST_USB` set to part of the drive's name, so it cannot erase whichever USB disk is found first.
