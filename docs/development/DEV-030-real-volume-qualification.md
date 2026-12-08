# DEV-030 — isolated real-volume failure qualification

Three opt-in Linux integration tests use a 32 MiB ext4 loopback filesystem
created exclusively by the dedicated qualification workflow. The helper
checks a different mount device, an explicit marker and a hard 64 MiB
allocation-attempt bound before filling; it never fills the runner's main
filesystem. Normal workspace tests compile but do not run the opt-in cases.
The workflow builds first, mounts a temporary image, runs tests serially
and unmounts/removes the image on exit.

- PCAPNG: previously sealed bytes remain intact after real ENOSPC,
  incomplete status is explicit, completion is refused, and healthy
  independent RAM Trace and disk spill continue through the full fixture.
- MDF4: real ENOSPC during rolling segment handling preserves the sealed
  prefix, forbids completion, and independent capture continues.
- Trace cache: cache ENOSPC produces storage-full counters and explicit
  gaps; the worker retries after space is released, while the independent
  durable PCAPNG recording contains every observation.

This is actual Linux filesystem allocation exhaustion, not a physical
SSD/power-loss or Windows-full-volume claim. Exact workflow and workspace
checks must pass before integration. No production code or shared task
status changed.
