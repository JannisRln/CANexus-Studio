# DEV-025 Linux preview startup sample

This is a small headless sample of the published Linux preview package from [CI run 46685578729, artifact 15510312324](https://github.com/JannisRln/CANexus-Studio/actions/runs/46685578729/artifacts/15510312324), built from commit `635dfb3`. The downloaded Ubuntu archive SHA-256 was `fe8c9569e0b3eb748a33dabba3a9b301051022f0634d0c72e29e9e1f1a10cc9f`; the extracted `canexus-studio` executable SHA-256 was `15b7b700c955c4305fa4360947d4e74011145507585628ecad11f98b728dedcd`.

## Method

Run the opt-in [`measure_startup.py`](../../crates/canexus-studio/packaging/measure_startup.py) with the packaged executable path. It creates private temporary XDG config/cache/state directories and invokes three sequential fresh app processes inside a private Xvfb display and D-Bus session. The default screen is 1440×900×24, `LIBGL_ALWAYS_SOFTWARE=1`, scale factor 1, three runs and a 2.5-second virtual capture. It requires the existing Linux X11 test tools (`xvfb-run`, `dbus-run-session`, `gdbus`, `xdotool`) and Python AT-SPI/GI support. No physical adapter or bus is used.

Startup time begins immediately before process launch. “Visible” ends when the app process has a visible X11 window titled `CANexus Studio`. “Native-ready” ends when AT-SPI exposes the `Start` button, `Stopped` status and `CAN ID` entry. Polling is 25 ms for the window and 50 ms for native readiness; this measures visible-window/accessibility readiness, not first-pixel presentation or hardware readiness. Idle main-process RSS is read after a 2-second settle from native-ready. Capture RSS is sampled every 100 ms during the virtual capture. The script starts and stops capture through AT-SPI, requires a positive accepted count, verifies zero RAM rejections, queue loss and Trace evictions, and confirms `Stopped` afterward.

The software renderer is forced. The operating-system page cache is not dropped. The run shares one Xvfb, D-Bus/AT-SPI service and temporary Mesa shader cache across its three app processes; these are fresh processes, while services and caches are shared across runs. The AT-SPI bus is enabled and the AT-SPI client initialized before the startup timers begin. The application's accessibility-tree registration after launch is part of the native-ready endpoint. First-sample timing differences are observed but are not isolated to a particular service or cache effect. RSS covers only the main application process, not Xvfb, D-Bus or AT-SPI. These three samples are descriptive and set no acceptance thresholds or general desktop performance claim.

## Observed sample

| Sample | Visible (ms) | Native-ready (ms) | Idle RSS (KiB) | Capture RSS max (KiB) | Accepted | RAM rejected / queue lost / Trace evicted |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 319.756 | 569.455 | 94,972 | 96,424 | 32 | 0 / 0 / 0 |
| 2 | 91.137 | 233.886 | 86,092 | 88,140 | 34 | 0 / 0 / 0 |
| 3 | 91.420 | 187.479 | 85,996 | 88,132 | 34 | 0 / 0 / 0 |

Medians and ranges: visible **91.420 ms** (91.137–319.756); native-ready **233.886 ms** (187.479–569.455); idle RSS **86,092 KiB** (85,996–94,972); capture RSS maximum **88,140 KiB** (88,132–96,424). The first sample had higher observed startup time and RSS; all rows are retained to show the spread, and no single cause is inferred. Each capture lasted 2.5 seconds and observed 32–34 accepted events.

## Reproduce

On Linux with the X11 and AT-SPI test dependencies installed:

```sh
python3 crates/canexus-studio/packaging/measure_startup.py /path/to/canexus-studio
```

Optional bounded settings are `--runs 3`, `--capture-seconds 2.5`, and `--timeout 15`. The script prints per-run JSON and median/range summaries. A useful separate check is the repository's existing [`test_x11_workflow.py`](../../crates/canexus-studio/packaging/test_x11_workflow.py); this startup sample does not replace broader GUI acceptance.

## DEV-024 diagnostic extension (2026-12-12)

The existing opt-in tool now supports up to 100 fresh processes, process-owned AT-SPI readiness/capture controls, nearest-rank p95 and count (alongside median and range), optional quiet CPU/RSS sampling and a binary SHA-256/settings manifest. The historical table above is unchanged. For example:

```sh
python3 crates/canexus-studio/packaging/measure_startup.py /path/to/canexus-studio --runs 20
python3 crates/canexus-studio/packaging/measure_startup.py /path/to/canexus-studio --runs 1 --settle-seconds 60 --idle-seconds 300
```

CPU is the difference of the main process's Linux user/system ticks divided by actual elapsed seconds, ticks per second and logical CPUs; raw inputs and observed RSS peak/end are reported. This excludes child processes, display services and GPU memory. CPU/RSS polling uses one-second intervals. The default retains the short 2-second settle, no CPU interval, and 2.5-second virtual capture. Combined idle/settle duration is bounded; run the long idle profile separately from the fresh-process startup trial. Every successful sample still verifies virtual capture and stop with zero reported loss. The tool forces Xvfb/software rendering, shares caches and does not measure first-present, idle repaint counts, input-to-present or cold OS caches; 20 samples are descriptive, not reference-hardware acceptance. Record renderer/driver, fixture and build provenance independently for the dedicated reference measurements. No native run is claimed for this extension until actual execution evidence is recorded.
