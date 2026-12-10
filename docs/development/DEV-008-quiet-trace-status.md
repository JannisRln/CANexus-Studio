# DEV-008/025: quiet live Trace status

Owner report (2026-12-10): the non-monotonic bus-event message and the Fixed/query status text repeatedly appear and disappear during live capture. These details are not useful in the normal engineering view.

## Implementation

- Remove the routine match count, Fixed grouping/scope sentence, match range and automatic query refresh status from the normal Trace layout (including Comparison Trace). Query details remain on the Refresh search tooltip; filter scope remains in the filter editor.
- Retain the reserved status strip for actual bus-event loss, unavailable ranges, query errors/limits, pause/unseen counts and explicit action feedback. Reserve its height even when empty. No capture, query or timestamp semantics change.
- Check time-merge eligibility only for a nonempty candidate bus-event slice. When real events cannot be safely merged, retain the explanation in the Bus events tooltip rather than inserting a label between the header and rows. Clear the per-view diagnostic when the candidate becomes empty or mergeable. No timestamp rewriting or implied loss of CAN frames.
- Remove the now-unused matching-row display cache and its repaint request.

## Traceability and verification

| Requirement | Evidence to verify | Status |
| --- | --- | --- |
| REQ-UX-012 / ADR-012 | Existing egui geometry regression (340/900 points), adjusted for empty status and automatic query updates | Added/updated; CI pending |
| REQ-TRACE-019/050 | Bus-event merge diagnostic regression: no candidates, out-of-order candidates, recovery, independent views; existing mixed-domain and merge tests retained | Added; CI pending |
| REQ-TRACE-001/021/022 | Native Windows/Linux acceptance verifies actual visible rows, Fixed headers, empty results and filtering rather than deleted status text | Updated; CI pending |

Local Rust toolchain and native GUI unavailable in this environment. No claim of successful rustfmt, Clippy, build, tests or exact-head CI until results are recorded. Native real-adapter visual acceptance remains open. DEV-008/025 requirement and task statuses unchanged. Do not merge before required exact-head checks pass; coordinate overlapping main.rs edits with #364.
