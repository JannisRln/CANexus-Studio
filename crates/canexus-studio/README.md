# CANexus Studio virtual analyzer

This desktop preview captures virtual Classic CAN and CAN FD in RAM. Start a session with **Start**, stop and drain it with **Stop**, and select a sequence in **Trace** to inspect its full payload. Click a column heading to sort. **Freeze view** holds the visible history while capture continues. The latest 512 frames are retained, and the status shows accepted frames, RAM admission rejections, receiver loss and history eviction separately.

The mode toggle in the Trace toolbar (accessible name **Fixed**) switches between **Chronological**, which shows individual frames, and **Fixed**, which keeps one row per message identity; press it again to return. Frames without payload show `RTR` (remote request) or `—` (DLC 0) in the Data column; copy, filters and export keep the empty value. Fixed updates the payload while keeping the selected message in the Inspector. Counts and cycle times describe the retained history.

Each mode remembers its filters and sort order while the preview is open. View filters accept a value or an inclusive range such as `2..10`. CAN IDs are hexadecimal, channel numbers start at 1, and time values are whole milliseconds. The CAN ID field supports exact IDs (`123`), inclusive ranges (`100..1FF`), bit masks (`120/7F0`), and comma-separated lists of up to 64 IDs (`123,456`). Prefix any one expression with `!` to exclude its matches (`!123`, `!120/7F0`). Masks compare `(id & mask) == (value & mask)`; zero bits ignore the corresponding ID bit, and `0` matches all numeric IDs. Both operands must fit in 29 bits. Standard and extended IDs are compared numerically; these expressions are view filters, not hardware acceptance filters. Numeric fields also accept comma-separated lists (up to 64 values) and `!` exclusions. The Data filter matches contiguous hex bytes (`12 AB`), wildcard nibbles (`A? ?? 12`) or explicit byte masks (`A0 00 12/F0 00 FF`). Prefix `=` for exact payload length (including empty payload `=`) and `!` for exclusion (`!=12 AB`). Right-click a visible cell to filter or exclude its displayed value, clear that column's filter, copy the cell, copy the displayed row as TSV in visible-column order, or select the frame for Inspector details. Right-click a column header to edit or clear its view filter. The **Active filters** menu lists all active columns (including hidden columns) and can clear them individually. These actions change only the active view. Missing cycle values cannot be used as numeric filters. Fixed mode also filters on the displayed count and cycle. **Clear filters** affects the current mode. **Follow** is available in Chronological mode.

**Save layout** remembers the split, tabs, active panes, and hidden panes. The app loads the saved layout on startup. **Restore layout** reloads it and **Reset panels** resets the current view. On Linux the file is under `$XDG_STATE_HOME/canexus-studio` or `$HOME/.local/state/canexus-studio`. On Windows it is under `%LOCALAPPDATA%\CANexus Studio`.

Right-click a panel tab and choose **Float Panel**, or hold Ctrl while dragging it outside the workspace. Craft opens native floating windows on X11 and Windows. On Wayland, floating panels stay in the app window. Use **Dock floating panels** in the toolbar or the command palette (Ctrl+K) to return all floating panels to the main workspace. To float or redock an individual open panel without dragging, press Ctrl+K in the main window, search for its command (for example **Float Comparison Trace** or **Dock Comparison Trace**) and press Enter. Commands that do not apply to the current layout are disabled. Redocking a panel leaves other floating panels in place.

**Save layout** captures both docked and floating panels. **Restore layout** reopens the saved arrangement, and **Reset panels** returns to the built-in layout. Docked-only saves retain the existing file format. Workspaces with floating panels use format version 2.

The native host queries connected monitors off the GUI thread while floating panels are present. On desktops with a common DPI scale, saved native positions are matched against the connected displays, and a topology change moves unreachable windows onto the main window's display without changing their panel contents. Mixed-scale displays and unavailable monitor information use the existing Craft fallback; **Dock floating panels** remains the explicit recovery action. Physical hot-plug and mixed-DPI acceptance are tracked separately.

For a visual review, open **Virtual desktop app** under the pull request's checks, then download **CANexus-Studio-desktop-screenshot** under the run's artifacts. It contains PNGs of both modes captured from the native Ubuntu app with virtual CAN data.

## Install

Download the appropriate artifact from a successful **Virtual desktop app** run in GitHub Actions. Extract its ZIP.

- Windows x64 with Direct3D 12: run the setup executable. It installs per user and creates a Start menu entry. Preview installers are unsigned.
- Ubuntu 24.04 amd64: run `sudo apt install ./CANexus-Studio-0.1.0-linux-amd64.deb`, then open **CANexus Studio** from the desktop menu.

## Build and test from source

```sh
cargo run --locked -p canexus-studio --release
cargo test --locked -p canexus-studio
```

To exercise the Linux/X11 app, pass a built or extracted binary to the [native workflow test](packaging/test_x11_workflow.py). It covers virtual capture, filters, layout, and AT-SPI actions.

The [keyboard-only X11 test](packaging/test_x11_keyboard.py) verifies starting capture, focusing and filtering by CAN ID, selecting a visible frame, reading Inspector details, and stopping capture using Tab, Space, and typed keys. AT-SPI is read-only in this test. Run it against a built or extracted binary:

```sh
/usr/bin/python3 crates/canexus-studio/packaging/test_x11_keyboard.py /path/to/canexus-studio
```

To exercise extended Trace filter expressions, header editors, cell actions and per-column clearing with native X11 keyboard and pointer input, run:

```sh
/usr/bin/python3 crates/canexus-studio/packaging/test_x11_workflow.py /path/to/canexus-studio --trace-filters
```

This isolated fixture uses a stopped virtual capture, verifies expected ID sets, match counts and the real X11 clipboard via `xclip`, and does not modify user workspace state. It additionally requires `xclip`.

For the standalone `component_showcase` example, the opt-in [Linux/X11 AT-SPI check](packaging/test_showcase_x11_atspi.py) verifies the showcase process identity, the named **Synthetic state** combo box and **Alarm threshold (mV, 0–5000)** entry, their visible labels, and Tab focus on a theme control. It does not launch the CANexus Studio analyzer or exercise capture. Run it against a built or extracted showcase binary:

```sh
xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/canexus-studio/packaging/test_showcase_x11_atspi.py /path/to/component_showcase
```

This check needs the system Python with PyGObject and the Atspi typelib, `at-spi2-core`, D-Bus, `gdbus`, `xdotool`, Xvfb, and xauth. It enables AT-SPI before launch, uses fresh temporary app state, and terminates the showcase when finished.

For an opt-in headless Wayland AT-SPI check, run [`run_atspi_wayland.sh`](packaging/run_atspi_wayland.sh) with an installed or extracted binary:

```sh
crates/canexus-studio/packaging/run_atspi_wayland.sh /path/to/canexus-studio
```

The X11 keyboard test needs the system Python with PyGObject and the Atspi typelib, `at-spi2-core`, D-Bus, Xvfb, xauth, and xdotool. The Wayland harness starts private D-Bus and Weston sessions, unsets `DISPLAY`, and runs the same AT-SPI checker; it needs Weston with the headless GL backend and `timeout`. Both harnesses isolate app state. Automated checks cover UI focus and AT-SPI actions, not human Orca or Narrator acceptance.

Use the repository's Rust 1.100.0 toolchain. Linux needs an X11 or Wayland desktop and a working OpenGL stack. The workflow builds native packages and runs `--smoke` on the packaged app. This mode starts virtual capture, checks Classic and FD frames, stops the session and exits. The normal app starts with capture stopped.

This preview uses the pinned Craft, egui and winit family from DEV-024. The crate is the sole active desktop member of the root workspace and uses the root Cargo.lock. Native Windows interaction, Wayland and accessibility acceptance for the production shell remain tracked separately. The preview scope is virtual analysis and RAM-only retention.

## Native docking fixture

```sh
cargo run --locked --manifest-path crates/canexus-studio/Cargo.toml --release --example dock_proof
```

The DEV-024 example renders synthetic Trace and Plot panels in a split dock using the
same locked renderer configuration as the preview. Pass `-- --smoke` to check that
both panel bodies become visible and close automatically. Windows CI runs this
check with Direct3D 12. The fixture does not start a capture session.

## Software version

Open **About** in the top menu bar or search **About CANexus Studio** in the command palette. The dialog displays `MAJOR.MINOR.PATCH.BUILD`, build channel, Git commit, platform and license, with a copy action. Use `canexus-studio --version` or `canexus-studio --build-info` (JSON) without launching the GUI. Main CI builds use the increasing desktop workflow run number, shared by Windows and Linux; local and PR builds have BUILD 0. See [CI policy](../../docs/development/CI.md#desktop-build-identity). Installers use the exact embedded binary version, not a separately incremented package number.
