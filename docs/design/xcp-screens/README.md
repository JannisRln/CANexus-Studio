# XCP detailed Design V2 screen catalog

2026-12-15 · Owner-requested review completion. These authored reference states extend the original Stitch V2 import and #455 overview without replacing shared tokens or the native egui/Craft host. Each screen has standalone responsive HTML (uses OS light/dark preference, no external assets) and 1280×720 vector visual references in dark and light. Static examples intentionally perform no hardware, save or write actions; exact geometry, component spacing, fonts and accessibility require native qualification. Illustrative values and disabled/unsupported capabilities are not implementation evidence.

[Requirements](../../requirements/xcp-workspace.md) · [Detail contract](../../requirements/xcp-session-lifecycle.md) · [Storage](../../requirements/xcp-project-storage-contract.md) · [Acceptance](../../requirements/xcp-acceptance.md) · [Overview](../xcp-workspace.md).

| Screen | Requirements (short IDs) | HTML | Dark SVG | Light SVG |
|---|---|---|---|---|
| XCP workspace | UX-001–003, 006, 010 | [HTML](01-workspace.html) | [Dark](01-workspace-dark.svg) | [Light](01-workspace-light.svg) |
| Global Widgets catalog and page template | UX-001–003 | [HTML](02-widget-catalog.html) | [Dark](02-widget-catalog-dark.svg) | [Light](02-widget-catalog-light.svg) |
| Hierarchical symbol search | UX-004–005, 017 | [HTML](03-symbol-search.html) | [Dark](03-symbol-search-dark.svg) | [Light](03-symbol-search-light.svg) |
| Collapsed and pinned Symbol Explorer | UX-003 | [HTML](04-collapsed-explorer.html) | [Dark](04-collapsed-explorer-dark.svg) | [Light](04-collapsed-explorer-light.svg) |
| ECU Session Manager and Property Inspector | UX-002, 010–013, 018 | [HTML](05-session-manager.html) | [Dark](05-session-manager-dark.svg) | [Light](05-session-manager-light.svg) |
| Connection policy and recovery | UX-010–013 | [HTML](06-connection-policy.html) | [Dark](06-connection-policy-dark.svg) | [Light](06-connection-policy-light.svg) |
| Measurement, Calibration and Variable Tables | UX-006–008 | [HTML](07-variable-tables.html) | [Dark](07-variable-tables-dark.svg) | [Light](07-variable-tables-light.svg) |
| Calibration dashboard — live tuning | UX-006–008 | [HTML](08-tuning-dashboard.html) | [Dark](08-tuning-dashboard-dark.svg) | [Light](08-tuning-dashboard-light.svg) |
| Typed Calibration Controls and Inspector | UX-008, 017 | [HTML](09-control-inspector.html) | [Dark](09-control-inspector-dark.svg) | [Light](09-control-inspector-light.svg) |
| Calibration Curve | UX-009 | [HTML](10-curve.html) | [Dark](10-curve-dark.svg) | [Light](10-curve-light.svg) |
| Calibration Map and heatmap | UX-009 | [HTML](11-map.html) | [Dark](11-map-dark.svg) | [Light](11-map-light.svg) |
| Calibration Dataset comparison and apply | UX-009, GIT-013 | [HTML](12-dataset.html) | [Dark](12-dataset-dark.svg) | [Light](12-dataset-light.svg) |
| DAQ Configuration and expert details | UX-013 | [HTML](13-daq.html) | [Dark](13-daq-dark.svg) | [Light](13-daq-light.svg) |
| Firmware impact review | UX-014–015 | [HTML](14-firmware-impact.html) | [Dark](14-firmware-impact-dark.svg) | [Light](14-firmware-impact-light.svg) |
| Symbol Resolution Manager | UX-015–016 | [HTML](15-symbol-resolution.html) | [Dark](15-symbol-resolution-dark.svg) | [Light](15-symbol-resolution-light.svg) |
| Project Explorer · modular resources | UX-018, GIT-011–014 | [HTML](16-project-explorer.html) | [Dark](16-project-explorer-dark.svg) | [Light](16-project-explorer-light.svg) |
| Create and publish shared/personal objects | GIT-012–014 | [HTML](17-shared-personal.html) | [Dark](17-shared-personal-dark.svg) | [Light](17-shared-personal-light.svg) |
| Typed discovery roots and file ownership | GIT-011–012 | [HTML](18-discovery.html) | [Dark](18-discovery-dark.svg) | [Light](18-discovery-light.svg) |
| External change and three-way conflict resolution | GIT-014–015 | [HTML](19-conflict.html) | [Dark](19-conflict-dark.svg) | [Light](19-conflict-light.svg) |
| XCP Packet Monitor | UX-001, 010–013 | [HTML](20-packet-monitor.html) | [Dark](20-packet-monitor-dark.svg) | [Light](20-packet-monitor-light.svg) |
| Virtual ECU and deterministic test fixture | UX-001, 010–013, 017 | [HTML](21-virtual-ecu.html) | [Dark](21-virtual-ecu-dark.svg) | [Light](21-virtual-ecu-light.svg) |

## Reference raster export

SVG is the committed visual reference (scalable, editable, no raster artifacts). PNG export can be generated locally from the standalone HTML using Chromium/Playwright; see [render-reference.py](render-reference.py). No PNG or native screenshot is claimed to have been generated or inspected in this documentation commit. Generated PNGs are review artifacts outside the ECU project, not a production dependency. Native comparison must cover the existing compact/comfortable, keyboard, accessibility and DPI matrix. The static screen catalog does not validate live interaction or exact font availability.
