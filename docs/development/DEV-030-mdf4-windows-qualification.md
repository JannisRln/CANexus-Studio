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
