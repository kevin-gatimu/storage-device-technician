Base: origin/main

# 02-fake-capacity-verify - Fake capacity probe & unbuffered surface verification

## Acceptance Criteria

- [x] **AC1** Pure-Rust `BlockDevice` abstraction + deterministic offset-seeded pattern generator/verifier under `src-tauri/src/storage/verify/` with zero new crates and sector-aligned I/O.
- [x] **AC2** Implements both `fastProbe` (binary-search wrap-around/drop detection) and `fullSurface` (streaming write -> sync -> read-back verify), guarded by `storage::assert_destructive_allowed`, with `AtomicBool` cancellation and bounded-memory Tauri `Channel<VerifyProgressEvent>` streaming.
- [x] **AC3** Cross-platform `OsBlockDevice` isolated behind `#[cfg(target_os = "...")]` using unbuffered/direct I/O flags (`FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH` on Windows, `O_DIRECT | O_SYNC` on Linux, sync on macOS) plus `SimBlockDevice` for deterministic unit testing.
- [x] **AC4** React UI (`src/components/VerifyPanel.tsx`, `src/App.tsx`, `src/App.css`) wires `start_verify_device` + `cancel_verify_operation` with mode toggle, Armed-only Start button, live progress/throughput, Genuine vs Fake/Faulty verdict banner, and a lightweight CSS-grid Sector Health Heatmap.
- [x] **AC5** Unit tests cover healthy drive, fake wrap-around drive, silent zero-drop drive, bad sectors, system-disk refusal, and cancellation; all quality checks (`tsc`, `vite build`, `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test`) pass.

## Worker Slices

- **Slice A (`implementer` / `flash`):** `src-tauri/src/storage/verify/` + `src-tauri/src/storage/mod.rs` + `src-tauri/src/lib.rs` (engine, OS device, Tauri commands, unit tests).
- **Slice B (`implementer` / `flash`):** `src/components/VerifyPanel.tsx` + `src/App.tsx` + `src/App.css` (streaming verify UI + heatmap).
- **Verification & Review (Neon):** Run checks + inspect diff against `blocking-violations.md`, apply trivial fixes or forward substantive fixes back to workers.
