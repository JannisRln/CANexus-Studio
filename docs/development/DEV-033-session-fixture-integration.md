# DEV-033 — Session fixture integration

Status: In Progress. Branch: `feat/DEV-033-session-fixture-integration`.
Parents: #134 `4d1be35` and #124 `045fcca`, both workspace and native
Windows/Linux CI successful. Integrate both parent PRs before this
follow-up; do not duplicate or squash their changes separately.
Scope: extract a shared borrowed fixture scheduler from #124 and route it
through #134's generation-scoped Ethernet input, retaining the original
checked-producer proof driver as a compatibility test harness.
Add end-to-end provider/Trace/Recorder evidence and loss tests. No GUI,
Trace storage or recording format changes; do not edit shared status
files while other PRs are active. DEV-017 remains a prerequisite.
