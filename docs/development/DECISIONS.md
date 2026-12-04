# Implementation decision log

Product architecture ADRs remain in docs/requirements. Append superseding decisions rather than silently editing historical decisions.

| ID | Date | Status | Decision | Rationale |
|---|---|---|---|---|
| DEV-DEC-001 | 2026-11-08 | Accepted | ChatGPT is the implementation interface; repository files, commits and CI are persistent state. | Reliable handoff between chats. |
| DEV-DEC-002 | 2026-11-08 | Superseded by DEV-DEC-007 | Commit directly to main; do not create PRs unless requested. | Original workflow preference. |
| DEV-DEC-003 | 2026-11-08 | Accepted | Track implementation tasks in BACKLOG.md, not GitHub Issues. | Versioned planning next to code. |
| DEV-DEC-004 | 2026-11-08 | GUI portion superseded by DEV-DEC-010 | Start with Rust, virtual CAN and a Slint Trace vertical slice. | Minimize integration risk. |
| DEV-DEC-005 | 2026-11-08 | Accepted | CAN Signal Generator and XCP-driven generation are post-v1. | Explicit release scope. |
| DEV-DEC-006 | 2026-11-08 | Accepted | CI on Windows and Linux validates docs now and Rust once a workspace exists. | Progressive verification. |

| DEV-DEC-007 | 2026-11-08 | Accepted | Use PRs and parallel branches when useful; allow direct pushes to main for small isolated changes. | Parallel development without unnecessary PR overhead; supersedes DEV-DEC-002. |

| DEV-DEC-008 | 2026-11-09 | Accepted | DEV-007 retains shared immutable source-local batches with inline-event-byte and batch-slot limits, evicts complete oldest batches, and pages in capture sequence order rather than assuming correlated wall-clock time. | Preserves raw provenance and typed zero-copy fan-out, makes RAM eviction deterministic and keeps ingress loss distinct; global pinned-Arc accounting and multi-clock correlation remain separate follow-ups. |

| DEV-DEC-009 | 2026-11-09 | Accepted | Close DEV-003 as the **single-window Slint/pbSlintDock feasibility spike** when its pinned dependencies compile/test on both Windows/Linux and docking/layout/engine float tests pass; move unimplemented native floating-window lifecycle/OS interaction evidence to DEV-022. DEV-008 depends on the verified spike, not native floating. | This records actual PR #12 evidence without claiming native windows or hiding the gap; unblocks independently testable Trace GUI work. Native floating remains a separate deliverable and may be developed in parallel in an isolated example. |

| DEV-DEC-010 | 2026-11-24 | Accepted direction | Adopt egui with Craft UI as the preferred workspace candidate. Verify dependency and native-platform gates in DEV-024 before production cutover. | [ADR-012](../requirements/26-adr-012-egui-craft-ui.md) records the migration and preservation of the headless Core. The DEV-003 verification history remains valid. |

| DEV-DEC-011 | 2026-11-24 | Accepted | Pin the workspace, development toolchain and CI to stable Rust 1.100.0. | Use the current stable compiler for the egui/Craft evaluation and keep the existing GUI building through cutover. [Rust release notes](https://blog.rust-lang.org/2026/11/12/Rust-1.100.0/) |

| DEV-DEC-012 | 2026-11-30 | Confirmed | Continue with egui and eframe as the production GUI direction and Craft as the preferred workspace implementation. Retain the Slint/pbSlintDock host as the comparison baseline through the DEV-024 and DEV-025 evidence gates. | The owner confirmed ADR-012 as the production direction for the development mission. [ADR-012](../requirements/26-adr-012-egui-craft-ui.md) |

| DEV-DEC-013 | 2026-12-03 | Accepted direction | Owner requires egui/Craft only. Remove Slint/pbSlintDock source, generated build integration and CI checkout from active development; use the existing desktop package in the root workspace. Retain the former host at `98e73db` in Git history. | Supersedes DEV-DEC-012's active retention clause only. Does not waive native accessibility, layout parity, performance or release acceptance gates. |

| DEV-DEC-014 | 2026-12-04 | Accepted | Use a soft target for shared capture batch bytes and an explicit admission ceiling with finite burst headroom. Keep the queue and Trace retention limits independently bounded. | The owner requested a soft memory budget so a brief consumer stall can use spare RAM. See [ADR-011](../requirements/22-adr-011-high-performance-core-architecture.md#capture-batch-target-and-burst-reserve). |

## Pending

- Precise v1 release feature matrix.
- Future crate extraction after dependency boundaries are proven. DEV-002 established the workspace and Rust is pinned to 1.100.0.
- Native egui/Craft floating lifecycle and per-backend interaction evidence (DEV-022), and third-party panel compatibility proof (DEV-026).
- Hardware adapter and recording format for later milestones.
