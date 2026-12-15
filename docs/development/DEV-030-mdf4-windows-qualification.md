# DEV-030 — Windows native MDF4 large-volume qualification

Extend the existing native Windows release qualification to use the same
explicit profile as Linux on manual dispatch or application of
`mdf4-8gib-qualification`. Ordinary PRs retain the 8 MiB smoke profile.
Validate the requested target/segment/seek limits and check the actual
runner temporary drive for target + 3 GiB free before writing. Run the
existing release tool; verify success, requested profile and recorded
bytes, retain the JSON summary and remove the temporary directory.

The release tool validates all native records, bounded pools, active
growth, rollover, index build/reopen and random seeks. The independent
asammdf reader remains Linux-only (dependency hashes are pinned for
Linux); do not claim independent Windows verification or physical SSD
qualification. A runner lacking space is an explicit failed gate, not
an inferred success. No production code, acceptance status or shared
backlog changes in this PR. Apply the existing qualification label to
request the large profile and record actual results before merge.

## Integrated evidence — 2026-12-08

Merged [#276](https://github.com/JannisRln/CANexus-Studio/pull/276) as `4e51d92`. Exact head `08e56bd` passed workspace, smoke and [large-volume qualification](https://github.com/JannisRln/CANexus-Studio/actions/runs/47993953080). Both platforms: 8,592,483,472 recorded bytes, 124,059,648 records, 257 segments, 1,894 live growth samples; capture peak 2,360,320 of 2,950,400 bytes; writer peak 65,664 of 65,664 bytes. Windows write 49,591 ms, index build/save 6,323 ms, reopen 58 ms, full read 14,351 ms, ordinal/time p99 seek 548,100/517,400 ns. Linux write 39,443 ms and asammdf 8.8.35 independent full verification 64,382 ms. Windows RSS unavailable. Physical SSD/hardware and independent Windows reader remain unverified.

## Independent Windows reader

The Windows job uses x64 CPython 3.12 and hash-checked binary wheels.
Both platforms run the same verifier against the native release tool.
It checks the requested profile, then opens each finalized segment with
asammdf and verifies frame contents, timestamps, continuity and totals.
The Windows artifact retains its name (`mdf4-windows-native`). Require
`ok: true`, the expected profile, an `independent_reader` version and
`independent_records` equal to `records`. An ordinary 8 MiB smoke run
does not qualify the 8 GiB profile or physical hardware.

[Run 49452295900](https://github.com/JannisRln/CANexus-Studio/actions/runs/49452295900)
on `e4008f0` passed on Windows and Linux. Each runner wrote 8,592,483,472
bytes across 257 segments. asammdf 8.8.35 verified all 124,059,648 records
in 126,641 ms on Windows and 64,960 ms on Linux. These are hosted runner
measurements. Physical SSD and hardware qualification remain open.
