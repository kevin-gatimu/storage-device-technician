# Storage Device Technician

Fast, ultra-lightweight cross-platform desktop utility built with **Tauri v2**, **Rust**, and **React** for diagnosing, verifying, benchmarking, formatting, partitioning, imaging, wiping, and recovering storage devices.

## Planned Capabilities

- **Fake Capacity & Surface Verify:** Fast binary-search probe and full unbuffered write/read verification (H2testw / f3probe style).
- **Read / Write Speed Benchmark:** Sequential 1 MiB and Random 4K throughput, IOPS, and latency percentiles.
- **Format Device:** FAT32 (including >32 GB), exFAT, NTFS, and ext4 with cluster alignment.
- **Partition Manager:** Inspect, create, resize, and repair GPT/MBR tables.
- **Backup & Restore:** Block-level `.img` imaging with optional zstd compression and checksum verification.
- **Retrieve Deleted Items:** Raw signature carving and filesystem-aware recovery (always to a separate drive).
- **Low-Level Wipe & Soft Clean:** Irreversible zero/random/NIST wipe plus reversible metadata clean (backs up partition table + boot sectors first).
- **S.M.A.R.T. & USB Inspector:** Drive health, wear level, temperature, and controller VID/PID checks.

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
