# Blocking violations — storage-device-technician

The single list of findings that block a merge or push. Both Neon's final review
and `code-reviewer` enforce this list.

## Storage & Data Safety

- Any destructive disk operation (write-verify, format, partition, wipe, image
  restore) that can execute without passing `storage::assert_destructive_allowed`
  and rejecting `is_system_disk == true` (sole exception: `resize_partition`,
  see `AGENTS.md`)
- Deleted-file recovery that allows writing recovered output onto the same
  physical device or mount point being scanned
- Reversible soft-clean that clears MBR/GPT/boot metadata before verifying the
  backup file was written and flushed to disk
- `unsafe` Rust block without a `// SAFETY:` comment explaining every invariant
  (especially Win32 / POSIX raw handle & IOCTL calls)
- Unaligned buffer I/O when `FILE_FLAG_NO_BUFFERING` / `O_DIRECT` is enabled
- Swallowing I/O errors (`let _ = ...` or empty `catch {}`) in write, verify,
  backup, restore, or wipe paths

## Cross-Platform & Bundle Size

- Platform-specific code outside `#[cfg(target_os = "...")]` that breaks builds
  on Windows, Linux, or macOS
- Removing or weakening `[profile.release]` size optimizations in
  `src-tauri/Cargo.toml` (`opt-level`, `lto`, `codegen-units`, `panic`, `strip`)
- Adding a heavy npm UI/chart library or unnecessary Rust dependency without
  explicit approval
- Loading an entire disk/partition image into RAM instead of streaming fixed-size
  chunks

## Quality & Hygiene

- Real credentials, tokens, or personal paths committed to the repo
- Committing `node_modules/`, `dist/`, `src-tauri/target/`, or disk images (`*.img`)
- Weakening or deleting a test case to make CI pass
- Failing `pnpm run typecheck`, `pnpm run build`, `cargo fmt --check`,
  `cargo clippy -- -D warnings`, or `cargo test`

## Before you report one of these

- Quote the offending line from the diff (`file:line`).
- Show the concrete failure scenario (input, OS target, compiler/test error).
- Only report issues introduced or touched by the diff.
