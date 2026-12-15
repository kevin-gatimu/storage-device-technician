# Security Policy

## Reporting a Vulnerability

If you discover a security or data-safety issue (such as a system-disk protection bypass, command injection, or path traversal in backup/recovery), please open a private security advisory on GitHub rather than a public issue.

## Safety Guarantees

- Destructive raw-disk operations enforce `storage::assert_destructive_allowed` and refuse `is_system_disk == true`.
- Release installers and in-app updates are cryptographically signed with Tauri minisign keys (`tauri-plugin-updater`).
