# DEV-033 synthetic Ethernet native validation

This capture-related Core-only PR requests the Windows/Linux native desktop workflow before integration. The new synthetic driver is independent of the desktop and preserves the existing CAN session and ingestion implementation. Native CI is requested to detect regressions, not to establish Ethernet GUI support or complete REQ-NET-014. Exact-head workspace and native results remain required before merge.
