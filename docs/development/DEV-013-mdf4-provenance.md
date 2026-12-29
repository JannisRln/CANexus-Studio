# DEV-013/031 — Lossless native MDF4 original provenance

Native MDF4 remains an independently interoperable standard file with a
calibrated integer-nanosecond timeline. The desktop rolling recorder now
opts into a required v2 companion, `mdf4-provenance.cnxp`. The v1 core
entry point and historic recordings remain readable with no provenance
claim. The companion contains an 8-byte magic, bounded JSON route table
length and calibration table, then a fixed 32-byte little-endian record
per selected native frame: output channel, origin, quality, reserved bytes,
original source sequence, original raw ticks, mapped nanoseconds. Source
identity, logical channel, clock domain, rational resolution, calibration
anchor/rate/validity and uncertainty are reconstructed exactly from the
route table. Epoch labels are local to the run. No UTC or synchronized
hardware claim. The companion uses one additional managed 64 KiB buffer,
is flushed on batch acknowledgement and synced/published before the run
marker. A missing/truncated companion prevents committed v2 access.

Indexed reading exposes `IndexedFrame::provenance` separately from the
calibrated replay time. Cache identity includes the companion; initial
index build reconciles every companion record with the standard frame's
channel/time and calibration. Random reads verify those fields again.
The ordinary replay FrameSource retains the calibrated timeline; GUI
Inspector display preserves that separation. Retained MDF4 bus events use the
same persisted route calibration for replay-time alignment only when all
events map to the frame page's saved reference epoch and inclusive uncertainty
intervals establish an unambiguous order. The original bus timestamp remains
available in its Inspector; unmapped events and overlapping intervals remain
independently placed and are reported in the Trace.

The companion can be salvaged explicitly into a new `.salvaged.cnxp` artifact.
Recovery validates the bounded route table and each complete fixed record
against its route and calibration, stops at the first invalid record, reports
truncation, and never modifies the source. The artifact has a distinct magic
and cannot be opened as a committed recording companion; it does not assert
that the MDF4 data files or original measurement completed successfully. The
CLI entry point is `recording-salvage-mdf4-provenance <COMPANION>
<NEW_ARTIFACT>`.

## Desktop Inspector delivery (2026-12-17)

Branch `feat/DEV-013-031-replay-provenance` carries the indexed original
metadata through `RecordedFrame` and the bounded offline Trace window.
Selecting an MDF4 frame displays its original source, sequence, channel,
raw ticks, clock domain, rational resolution, origin, quality and calibrated
reference uncertainty in the Inspector's advanced properties. It does not
replace the standard file's calibrated replay timeline. Per-frame metadata
is discarded with the corresponding bounded Trace-window entry and on seek.
Focused Core provenance/salvage tests pass locally. Studio focused tests still
need exact-head verification; exact-head CI and native Inspector review remain
required.

This is structural matching, not cryptographic authentication; externally
mutated or malicious files are unsupported. The per-segment size cap applies
to MDF4 data files; the companion is an additional 32 bytes per recorded
frame plus bounded metadata and does not roll independently.

The run directory may also contain `xcp-daq-contexts.jsonl`, the XCP decode
contexts (DEV-DEC-049). It is no part of the marker and does not make a run
inconsistent.

Cross-platform test: source and domain IDs beyond 32 bits, original
rational ticks, nonzero uncertainty, source channel remapping, filter,
rollover, persisted index reopen, random ordinal lookup and missing
companion rejection. Exact-head tests required before integration.
