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
Inspector display of the original fields and single-file salvage of the
companion are follow-up consumers. This is structural matching, not
cryptographic authentication; externally mutated or malicious files
are unsupported. The per-segment size cap applies to MDF4 data files;
the companion is an additional 32 bytes per recorded frame plus bounded
metadata and does not roll independently.

Cross-platform test: source and domain IDs beyond 32 bits, original
rational ticks, nonzero uncertainty, source channel remapping, filter,
rollover, persisted index reopen, random ordinal lookup and missing
companion rejection. Exact-head tests required before integration.
