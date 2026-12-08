# DEV-030 — Native MDF4 storage-mode acceptance

REQ-LOG-006: exercise all four independent combinations of RAM Trace,
temporary disk history and native MDF4 durable logging on an actual
generation-scoped capture session. Verify shared backing storage, bounded
capture and writer pools, file inventory, filtered recordings, calibrated
time and payload equality, stop during continuing capture, full Trace
history (spill + RAM), and cache clear without changing the durable run.
Reuse the existing genuine ext4 ENOSPC and 8 GiB qualification gates.
Synthetic cross-platform fixture; physical hardware, global multi-session
budget policy and pre-trigger acceptance are separate gates.

No production code or shared planning files changed. Exact-head workspace
and format validation are required before merging.
