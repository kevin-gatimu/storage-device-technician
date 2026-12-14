---
name: task
description: Runs the Neon-orchestrated task workflow for storage-device-technician — Neon plans and delegates implementation/tests/verification to weaker/faster models, then reviews and applies or forwards changes until clean.
---
# Neon-Orchestrated Task Workflow — storage-device-technician

The user describes a task in the chat. **Neon** is the lead orchestrator and
final reviewer; faster/weaker worker models execute scoped prep, coding,
testing, and mechanical verification. Shared rules live in `AGENTS.md`.

**Slug:** short kebab-case task name, e.g. `fake-capacity-probe`.
**Base:** `origin/main` unless the user names another branch.

## Steps

1. **Acceptance Criteria (Neon):** Write concrete, checkable AC items from the
   user's request (behavior, safety guards, cross-platform compilation, tests).
   For a bug, include "the reproduction no longer reproduces".
2. **Prep (fast worker — `task-prep`):** Collect git state, baseline quality
   checks, relevant files in `src/` and `src-tauri/src/`, and draft checklist.
   Reports facts only; no design decisions.
3. **Checklist & Plan (Neon):** Write `.claude/tasks/<slug>.md` starting with
   `Base: origin/<branch>`, listing each AC item and concrete implementation
   slices. Split slices so workers never edit the same file concurrently (e.g.,
   Rust storage engine vs. Tauri command bindings vs. React UI vs. tests). Only
   Neon edits `.claude/tasks/<slug>.md`.
4. **Delegate Implementation & Tests (worker models — `implementer`, `unit-test-writer`):**
   - Dispatch scoped slices to `implementer` (fast/weaker model) with exact
     file boundaries, trait/type contracts, and AC items.
   - Dispatch test cases (mocked block devices, failure paths, system-disk
     refusal, alignment edge cases) to `unit-test-writer`.
   - Workers report back with changed files, AC evidence, and command output.
5. **Mechanical Verification (fast worker — `verifier`):** Run frontend
   `typecheck` + `build`, Rust `fmt --check` + `clippy` + `test`, and the
   blocking-violations diff scan. Reports raw output only.
6. **Review & Change Loop (Neon):** Review the diff against the AC and
   `.claude/agents/references/blocking-violations.md`:
   - **Clean:** Mark AC items done and proceed to Finish.
   - **Small/localized issue** (typo, missing guard, minor refactor): Neon
     applies the fix directly and re-runs `verifier`.
   - **Substantive/slice issue** (wrong algorithm, missing error handling,
     incomplete tests): Neon forwards a concrete change request (`file:line`,
     quoted code, failure scenario, exact expected fix) back to the responsible
     worker (`implementer` or `unit-test-writer`), then re-verifies and
     re-reviews until zero blocking findings remain.
7. **Finish (Neon):** Report **Needs from you** (hardware-only tests, commit/push
   approval, open questions) followed by the AC verification table (AC item,
   met yes/no, evidence).

## When to stop

Keep moving through steps 1–6 without interrupting the user unless blocked by
missing requirements or before destructive/outward-facing actions (committing,
pushing, tagging, or writing to real physical storage devices).
