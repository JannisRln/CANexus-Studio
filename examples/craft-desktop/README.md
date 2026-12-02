# CANexus Studio virtual analyzer

This desktop preview captures virtual Classic CAN and CAN FD in RAM. Start a session with **Start**, stop and drain it with **Stop**, and select a sequence in **Trace** to inspect its full payload. Click a column heading to sort. **Freeze view** holds the visible history while capture continues. The latest 512 frames are retained, and the status shows accepted frames, RAM admission rejections, receiver loss and history eviction separately.

Use **Chronological** to see individual frames, or **Fixed** to keep one row per message identity. Fixed updates the payload while keeping the selected message in the Inspector. Counts and cycle times describe the retained history.

Each mode remembers its filters and sort order while the preview is open. View filters accept a value or an inclusive range such as `2..10`. CAN IDs are hexadecimal, channel numbers start at 1, and time values are whole milliseconds. The Data filter matches contiguous hex bytes such as `12 AB`. Fixed mode also filters on the displayed count and cycle. **Clear filters** affects the current mode. **Follow** is available in Chronological mode.

**Save layout** remembers the split, tabs, active panes, and hidden panes. The app loads the saved layout on startup. **Restore layout** reloads it and **Reset panels** resets the current view. On Linux the file is under `$XDG_STATE_HOME/canexus-studio` or `$HOME/.local/state/canexus-studio`. On Windows it is under `%LOCALAPPDATA%\CANexus Studio`.

For a visual review, open **Virtual desktop app** under the pull request's checks, then download **CANexus-Studio-desktop-screenshot** under the run's artifacts. It contains PNGs of both modes captured from the native Ubuntu app with virtual CAN data.

## Install

Download the appropriate artifact from a successful **Virtual desktop app** run in GitHub Actions. Extract its ZIP.

- Windows x64 with Direct3D 12: run the setup executable. It installs per user and creates a Start menu entry. Preview installers are unsigned.
- Ubuntu 24.04 amd64: run `sudo apt install ./CANexus-Studio-0.1.0-linux-amd64.deb`, then open **CANexus Studio** from the desktop menu.

## Build and test from source

```sh
cargo run --locked --manifest-path examples/craft-desktop/Cargo.toml --release
cargo test --locked --manifest-path examples/craft-desktop/Cargo.toml
```

To exercise the Linux/X11 app with virtual capture and keyboard input, build the preview and pass the binary to the [native workflow test](packaging/test_x11_workflow.py). That broader test includes AT-SPI actions for filters and layout. The [keyboard-only test](packaging/test_x11_keyboard.py) separately verifies starting capture, focusing and filtering by CAN ID, selecting a visible frame, reading its Inspector details, and stopping capture using Tab, Space and typed keys. AT-SPI is read-only in this test. It starts a private Xvfb display and D-Bus session and uses a temporary workspace profile.

Run the keyboard-only test against a built or extracted package executable:

```sh
/usr/bin/python3 examples/craft-desktop/packaging/test_x11_keyboard.py /path/to/canexus-studio
```

The system Python needs PyGObject and the Atspi typelib. The session also needs `at-spi2-core`, `dbus`, `xvfb`, `xauth` and `xdotool`; the script reports missing commands or Python bindings directly. This automation verifies focus and control paths only; it is not human Orca or Narrator acceptance.

Use the repository's Rust 1.100.0 toolchain. Linux needs an X11 or Wayland desktop and a working OpenGL stack. The workflow builds native packages and runs `--smoke` on the packaged app. This mode starts virtual capture, checks Classic and FD frames, stops the session and exits. The normal app starts with capture stopped.

This preview uses the pinned Craft, egui and winit family from DEV-024. The crate remains isolated from the legacy GUI workspace while native Windows interaction, Wayland and accessibility acceptance for the production shell are tracked separately. The preview scope is virtual analysis and RAM-only retention.

## Native docking fixture

```sh
cargo run --locked --manifest-path examples/craft-desktop/Cargo.toml --release --example dock_proof
```

The DEV-024 example renders synthetic Trace and Plot panels in a split dock using the
same locked renderer configuration as the preview. Pass `-- --smoke` to check that
both panel bodies become visible and close automatically. Windows CI runs this
check with Direct3D 12. The fixture does not start a capture session.
