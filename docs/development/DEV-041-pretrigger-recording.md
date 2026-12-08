# DEV-041/013 — Triggered recording prehistory and startup hand-off

Configured 0–60 seconds (off by default), saved machine-local alongside
other recorder preferences. The capture tap retains at most 512 shared
capture batches while idle; it creates no files before the trigger.
The capture pool reserves headroom for history + the 64-batch startup/live
queue, and all references are released on generation reset. Whole
overlapping batches are selected using the trigger engine's source-clock
time. A two-second dispatch margin is retained where capacity allows.
The selected prefix and arrivals during asynchronous writer creation are
handed off under the same lock as live admission, without disk I/O or
duplicates. Manual start also stages arrivals from the start request.
Overflow or known upstream loss during startup fences the recorder;
Stop during startup immediately fences the pending queue. Insufficient
prehistory is shown explicitly; exact frame boundary is batch-granular.
No physical clock correlation or guaranteed five-second history at
arbitrary bus rate is asserted; high-rate truncation is visible.

Acceptance test: a deterministic session with one frame per second,
five-second prehistory, no files while waiting, two arrivals before UI
poll, a stop fence and one later excluded arrival; reopen PCAPNG and
compare exact sequences. Existing trigger workflow tests remain. This
increment is independent of MDF4 provenance PR #284; both formats share
the same routing. Full Windows/Linux workspace and native desktop checks
required.
