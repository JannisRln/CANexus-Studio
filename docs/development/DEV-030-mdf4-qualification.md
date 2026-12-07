# DEV-030/031 — Native MDF4 long recording and index qualification

Stacked on #243/#258; no changes to the existing PCAPNG qualification,
GUI, shared planning or production recorder/index code.

The release example `mdf4_long_recording NEW_DIRECTORY TARGET_BYTES SEGMENT_BYTES SEEKS`
uses an actual generation-scoped CaptureSession, two subscribers (recording
and independent Trace fan-out), the asynchronous rolling MDF4 writer and
two small managed pools. The source is deterministic and paced before
admission to avoid treating synthetic producer overload as a disk limit.
All health counters, acknowledged on-disk growth before Stop, buffer peaks,
lease release, rollover, final counts and every indexed read-back frame
must match. It reports build+save, cache reopen, full indexed read, random
ordinal and time seek p50/p95/p99/max, managed peaks and Linux process
high-water RSS (null where unavailable). No asserted timing target.

The external Python qualification invokes the release binary with an
exclusive temporary run directory, checks free space first, and verifies
every record independently with pinned asammdf/NumPy. Per-segment groups
are checked for ID, IDE, DLC, DataLength, direction, FD/BRS/ESI, payload
(including zero padding), time and bus channel. Ordinal reconstruction
from unique expected timestamps checks continuity and duplicates across
groups and files. Only one segment's arrays are retained, with 16,384-row
payload comparison chunks. Segment cap 64 MiB; target cap 16 GiB.
Cache is outside the recording. Only the JSON summary is uploaded; the
temporary run is removed even on verification failure.

CI: `MDF4 recording qualification` runs an 8 MiB target, 1 MiB segments,
128 seeks per mode on qualifying PRs, plus the same native-only release
run on Windows. Manual dispatch defaults to 8 GiB, 32 MiB segments and 1024
seeks. Applying the explicit PR label `mdf4-8gib-qualification` also requests
that exact large profile; ordinary PR updates stay small even if the label
is present. Independent package pins currently cover Linux x86_64 only.
A Windows large-volume run, SSD qualification, unpaced sustained
hardware/reference rate, injected physical disk exhaustion and full
REQ-LOG-006 combinations with MDF4 remain separate acceptance work.
No final standard-format decision. Do not equate small fixture success
with 8 GiB acceptance. The PR label is an explicit opt-in for environments without a dispatch API.

Local Linux invocation after installing the existing pinned dependencies:

```sh
cargo build --release --locked -p canexus-core --example mdf4_long_recording
python scripts/mdf4_long_qualification.py \
  --binary target/release/examples/mdf4_long_recording \
  --bytes 8589934592 --segment-bytes 33554432 --seeks 1024 \
  --temp-root /path/to/ssd --summary mdf4-qualification.json
```

REQ-LOG-001/004/005/006 and REQ-TRACE-046/047/048 partial evidence only.
