# Contributing to Storage Device Technician

Thank you for contributing! Default branch and PR target: `main`.

## Development Setup

Requirements:
- Node.js 22+ and `pnpm` 10+
- Rust toolchain (`rustup`, `cargo`, `rustfmt`, `clippy`)
- Tauri v2 platform prerequisites (WebView2 on Windows, `libwebkit2gtk-4.1-dev` on Linux, Xcode CLT on macOS)

```bash
pnpm install
pnpm tauri dev
```

For safe browser UI testing without touching real disks:
```bash
pnpm dev
# Open http://localhost:1420/?mock=1
```

## Quality Checks

Run before opening a PR:

```bash
pnpm run typecheck && pnpm run build
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path src-tauri/Cargo.toml
```

## Safety & Review Standards

- Never allow destructive disk operations on `is_system_disk == true`; always guard with `storage::assert_destructive_allowed`.
- Never write recovered files or backups onto the same physical device being scanned.
- Keep `unsafe` blocks to a minimum and document every invariant with a `// SAFETY:` comment.
- Keep bundle size lean — avoid adding heavy npm UI libraries or redundant Rust crates.
- Follow Conventional Commits (`feat`, `fix`, `docs`, `test`, `refactor`, `ci`, `chore`).
