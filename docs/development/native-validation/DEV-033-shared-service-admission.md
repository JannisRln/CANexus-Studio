# DEV-033 shared service admission — native validation

PR #298 changes the capture service's admission policy and authorization checks, including active virtual approvals on Ethernet. Per CI.md, opt in to the full Windows/Linux native desktop suite before merging.

The preceding exact head `7fac8cf` passed all four workspace/project-state jobs ([CI run 48148783250](https://github.com/JannisRln/CANexus-Studio/actions/runs/48148783250)), including the comparative publication fixture. The new revision requires fresh workspace and native results. This is a validation request, not a passed native acceptance or a public SDK freeze. The shared desktop plugin integration is separate (#301); no physical NIC or hardware qualification is claimed.
