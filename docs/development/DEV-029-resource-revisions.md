# DEV-029 — Resource revision monitoring

Status: implementation in progress on `feat/DEV-029-project-input-containment`, PR #236. Scope is an extension of the scoped input implementation. No requirement status promotion.

## Requirements and decision

- REQ-UX-011 (Accepted): large project loading and resource observation must stay off the UI thread; stale results must not attach to another project.
- REQ-PATH-003/007/012 and REQ-PROJ-003/007: independent worktrees, scoped inputs, per-resource failures.
- REQ-XCP-ELF-001 / REQ-MEAS-020 (Proposed): provide a revision foundation for later artifact/session invalidation; no XCP or measurement binding changes in this PR.

A file observation is a metadata revision (length, modification time, optional creation time, plus Unix device/inode/change time), not a content hash, signature, or ECU identity. A portable metadata check avoids repeatedly reading multi-gigabyte ELF files. Missing/unreadable/linked paths are explicit observations. On Windows and filesystems with coarse timestamps, writes preserving metadata can evade detection. A manual reload is always available. A future use-site content identity check remains necessary for calibration/flash authorization.

## Implementation

- `ResolvedResource::revision` is captured at load time, together with the resource's status.
- `ResourceWatch` records the baseline of the opened project and scans scoped inputs in configuration order; its maximum size is governed by the project schema (256 entries per kind).
- The desktop schedules at most one metadata worker every two seconds, even across project switches. Generation tags discard old scan results. No read, stat, hashing or blocking wait occurs on the GUI thread.
- Resource changes (including creation, deletion and linked replacements) appear in the Project details and a persistent summary while detected. The user explicitly selects **Reload project**; interpreting live or recorded data is never silently changed by a periodic scan. A reload replaces project DBC imports, retains manual DBCs and uses the existing project-generation stale-result guard. Project signal selections associated with replaced DBC IDs may need to be selected again.
- Project DBC imports carry the exact metadata revision and recheck the scoped path and open file before reading and after parsing. If the file changed, the result is rejected and other inputs continue.
- No new Rust dependencies, no writes into ECU projects, no changes to capture hot paths or transmission authorization.

## Verification

New headless tests: multi-kind edits/creation/deletion, independent worktrees, revision mismatch at open and after read, Unix same-size atomic replacement and symlink replacement. Desktop tests: scan does not implicitly replace imports, explicit reload sets new baseline, old scan result rejected, modified DBC before import rejected. Existing link and project isolation tests remain in the suite. Local Rust tools are unavailable; exact-head Windows/Linux workspace and native desktop checks required before integration.

## Limits

Metadata observations cannot detect every same-metadata change or prove atomic filesystem containment. This increment does not implement a general filesystem sandbox, full artifact hashing, automatically rebind XCP symbols, parse ELF/A2L/EDS/diagnostics/scripts, or complete DEV-029. Old loaded DBC interpretations are explicitly flagged rather than silently removed during a capture; explicit reload replaces them.
