# AGENTS.md — storage-device-technician

Instructions for AI coding agents working in this repo. Default branch and PR
target: `main`. Run every command from the repo root.

## Layout and ownership

| Area          | Path                         | Notes                                                                 |
| ------------- | ---------------------------- | --------------------------------------------------------------------- |
| Frontend UI   | `src/`                       | React 19 + TypeScript + Vite (lean, zero heavy UI/chart dependencies) |
| Rust Backend  | `src-tauri/src/`             | Tauri v2 commands (`lib.rs`) and cross-platform storage engine        |
| Storage Core  | `src-tauri/src/storage/`     | Device discovery, fake-capacity verify, benchmark, format, partition, image, recovery, wipe, SMART |
| Workflows     | `.github/workflows/`, `.claude/` | CI pipelines and Neon-orchestrated agent workflow                 |

Never commit `node_modules/`, `dist/`, `src-tauri/target/`, or raw disk images
(`*.img`, `*.bin`, `*.raw`).

## Storage & safety promises

- **System disk protection:** Never permit destructive operations (write-verify,
  format, partition, wipe, restore) on a disk with `is_system_disk == true`.
  Always guard through `storage::assert_destructive_allowed`.
  **Only exception:** resizing an existing partition (`resize_partition`) is
  allowed on the system disk so users can extend or shrink `C:`. It must still
  pass `validate_resize_request` and OS-reported size limits.
- **Direct unbuffered I/O:** Capacity verification and speed benchmarks must
  bypass OS page cache (`FILE_FLAG_NO_BUFFERING` on Windows, `O_DIRECT` on
  Linux, `F_NOCACHE` on macOS) and respect `logical_sector_size` alignment.
- **Recovery target safety:** Deleted-file recovery must refuse to write
  recovered files onto the source device being scanned.
- **Reversible soft-clean:** Soft-clean must persist a verified backup of the
  MBR/GPT header and boot sectors before clearing partition metadata.
- **Cross-platform:** Keep OS-specific calls isolated behind `#[cfg(target_os = "...")]`
  modules under `src-tauri/src/storage/` so Windows, Linux, and macOS all compile.

## Bundle size & performance promises

- Target minimal installer/binary size (~3–6 MB) and instant startup.
- Keep `[profile.release]` in `src-tauri/Cargo.toml` optimized for size
  (`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `panic = "abort"`,
  `strip = true`).
- Do not add heavy npm UI/charting libraries or redundant Rust crates without
  explicit approval.
- Stream progress from Rust to React via Tauri `Channel<T>` so large disk scans
  use bounded memory.

## Neon Orchestrator–Worker–Reviewer workflow

This repo uses a tiered model workflow (see `.claude/skills/task/SKILL.md`):

1. **Neon (Orchestrator):** Defines Acceptance Criteria (AC), writes the task
   checklist in `.claude/tasks/<slug>.md`, and splits work into non-overlapping
   slices (Rust storage module, Tauri commands, React UI, tests).
2. **Faster/Weaker Workers:**
   - `task-prep` (light/fast model): gathers git state, baseline checks, and code locations.
   - `implementer` (worker model): implements one scoped slice at a time.
   - `unit-test-writer` (worker model): writes unit/integration tests (mocked block devices, safety guards, failure paths).
   - `verifier` (light/fast model): runs build, typecheck, `cargo clippy`, `cargo test`, and rule scan.
3. **Neon (Reviewer & Gatekeeper):** Reviews the worker's diff against the AC
   and `.claude/agents/references/blocking-violations.md`:
   - **Small/local fix:** Neon applies the fix directly and re-runs verification.
   - **Slice-level or logic fix:** Neon forwards exact `file:line`, failing
     scenario, and required change back to the worker, then re-reviews until clean.

## Quality checks

```bash
# Frontend
pnpm run typecheck && pnpm run build

# Rust backend
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
```

Never weaken a test or delete a case to get green.

## Review

What blocks a merge is listed in
[blocking-violations.md](./.claude/agents/references/blocking-violations.md).

## Commits

Conventional Commits (`feat`, `fix`, `docs`, `test`, `refactor`, `ci`, `chore`,
…), optional scope `storage`, `ui`, `tauri`, `ci`. Concise lowercase subject.
No `Co-Authored-By` or AI attribution. Ask before outward-facing or destructive
actions (pushing, force-pushing, tagging, releasing, or running raw disk writes
against real hardware).
