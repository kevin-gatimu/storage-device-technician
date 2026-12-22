Base: origin/main (after 13-technician-usability)

# 14-recovery-and-maintenance - Metadata recovery, UI tests, hardening

## Acceptance Criteria

- [ ] **AC1** NTFS recovery reads deleted MFT records and restores names, folders, and fragmented (non-resident) data runs.
- [ ] **AC2** FAT32/exFAT recovery reads deleted directory entries and flags results whose cluster chain is uncertain.
- [ ] **AC3** Parsers are read-only, bounded in memory, and return errors instead of panicking on corrupt input (the release build uses `panic = "abort"`).
- [ ] **AC4** UI tests cover arm/disarm, confirmation, system-disk blocking, and cancel. Needs owner approval for the test dependencies.
- [ ] **AC5** `PartitionPanel.tsx` and `RecoveryPanel.tsx` are split into focused components with no behaviour change.
- [ ] **AC6** A restrictive CSP replaces `null`; previews, IPC, and the updater still work.
- [ ] **AC7** Changelog covers 0.1.1 onward.

## Slices

- [ ] **A** NTFS parser, then **B** FAT/exFAT parser (Rust).
- [ ] **C** UI tests before **D** the component split.
- [ ] **E** CSP and changelog.
