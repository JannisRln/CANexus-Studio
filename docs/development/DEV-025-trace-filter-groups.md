# DEV-025 Trace named Pass / Stop filters — implementation candidate

Requirements: REQ-TRACE-059 and REQ-TRACE-060 (owner direction in PR #311); REQ-TRACE-010/011/012/018/027/049/051 and REQ-PROJ-011.

> Since DEV-DEC-062 each group holds a Pass and a Stop list. This page records the first implementation.

Scope:
- Bounded per-Trace model (32 groups, 128 rules) with stable identities, independently enabled names, duplicate/remove, global bypass, atomic multi-rule add/move and exact duplicate coalescing.
- Typed standard/extended ID, channel and explicit DBC resource/scope/message/signal bindings; signal presence and existing physical/range/enum expression grammar; missing enabled bindings fail closed.
- Existing Trace query and page predicates, DBC generation invalidation, shared group configuration for both Trace modes, portable DBC paths in workspace serialization.
- egui group editor and drop targets, source drag from Trace messages, expanded signal rows, Inspector and Signal Explorer; Ctrl/Shift batch selection; staged source and move menu alternatives.

Verification:
- Added deterministic Rust tests for groups, toggles, bypass, Stop precedence, atomic move, duplicate identity, serde round trip, 11/29-bit ID distinction, DBC multiplexing and missing bindings.
- No local Rust compiler, rustfmt or repository checkout in the chat environment. Exact-head workspace, Clippy, formatting and native Windows/Linux acceptance are outstanding.
- Native GUI drag/drop, persistence relocation and large-history benchmarks still require evidence. Raw-value predicates, logical network identity beyond the current per-source/channel Trace model, and cross-native-window drag are not qualified. The existing Fixed aggregation and page-only replay semantics are preserved.
- No requirement is promoted to Implemented/Verified. Do not merge until the required CI gates and relevant acceptance are satisfied.

Branch: `feat/DEV-025-trace-filter-groups`. Coordinate overlapping project UI work with DEV-029 and the existing desktop integration PRs; no recorder, hardware or measurement-routing behavior changed.
