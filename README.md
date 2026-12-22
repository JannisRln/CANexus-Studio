# CANexus-Studio

CANexus-Studio is a cross-platform CAN engineering application in development.

## CANopen Network Explorer

Open **CANopen Network Explorer** and select **All channels**, a measurement channel or a node in the network tree. **All channels** shows the devices and the history of the whole network and sends nothing. A channel targets every node on that channel and requires explicit broadcast confirmation. Selecting the same node again keeps it selected. The **Network** menu opens simulation and EDS / DCF setup.

Use **EDS / DCF** to assign a device description. The **Object Dictionary** separates file values, verified readings and editable drafts. Read and Write select the operation. The final confirmation sends a request only on an eligible bench. One physical SDO operation is allowed per capture. **PDO** decodes retained frames using the selected description. Starred objects from the applied mapping show sampled trends in the node overview. **SYNC** counts received candidates. Both views are passive.

**History** retains the latest 256 NMT, heartbeat change, boot-up and emergency events per channel alongside separate SDO and EMCY observations. A broadcast is visible on each node of its channel. Use Trace for continuous traffic.

## Virtual analyzer preview

**Latest installer:** open the [successful main builds of the desktop workflow](https://github.com/JannisRln/CANexus-Studio/actions/workflows/craft-desktop-proof.yml?query=branch%3Amain+event%3Apush+is%3Asuccess); the top run is the newest installable build. Download `CANexus-Studio-windows-latest` (`*-setup.exe`) or `CANexus-Studio-ubuntu-24.04` (`*.deb`) from its *Artifacts* section (GitHub sign-in required; artifacts are kept 90 days). Documentation-only merges do not rebuild the installer, so that run can be older than the newest main commit; About and `--build-info` show its exact revision.

Install the Windows x64 or Ubuntu 24.04 amd64 package from that build. The preview includes virtual Classic CAN and CAN FD live capture, Start/Stop, a filterable Trace, and a frame inspector. See the [install and build guide](crates/canexus-studio/README.md).

## Demo vehicle: Trace decoding and XCP

On the start screen choose **Open demo project**. Studio writes a small project
(DBC, TriCore-layout demo ELF, one XCP ECU object and two prepared pages) to the
per-user state folder (`~/.local/state/canexus-studio/demo-project-v2` or
`%LOCALAPPDATA%\CANexus Studio\demo-project-v2`), opens it and selects the
capture source **Virtual vehicle (demo DBC + XCP ECU)**. Existing files there
are never overwritten; delete the folder to restore the bundled state. All data
is synthetic.

- **Main** page, **Start**: the Trace shows the simulated powertrain bus
  (Classic CAN, `can1_powertrain`) and chassis bus (CAN FD with BRS,
  `can2_chassis`). Pick the **Combined** or **Semantic** profile to see message
  names and decoded signals, including value tables and a multiplexed message.
- **XCP Workspace** page: the simulated ECU answers on CAN 1, master `7F0`,
  slave `7F1`. In **XCP Session Manager** press **Simulated ECU route**, then
  **Use simulated ECU settings**, **Validate dynamic DAQ mapping**, confirm both
  checkboxes and start. The session reads the ECU's EPK and compares it with
  the ELF, configures a dynamic DAQ list from the symbols selected in **Symbol
  Explorer** and streams live values into **XCP Live Plot** and **XCP Values**.
  The bus signals and the XCP values come from the same engine model.

### Real ECU: Vector interface and TriCore ELF

1. Create a project and add the firmware ELF (HighTec or Tasking, DWARF 2 or
   later; a GNU build ID is not required). Add the XCP ECU (**Add ECU…**) with
   its CAN route.
2. Measurement configuration: select the Vector channel as the only channel,
   enable transmission for it and start the capture.
3. **Symbol Explorer**: inspect the ELF and select static scalar measurements.
4. **XCP Session Manager**: enter the route, choose **Dynamic DAQ** and the
   event channel. Enter the read-only RAM ranges (for TC3xx typically DSPR at
   `70000000`, LMU at `90000000`; leave ECU start empty for identity mapping).
5. ECU identity: **EPK in flash** uses the ELF symbol containing `epk` or the
   A2L `ADDR_EPK`; the ECU must hold exactly the ELF's flash bytes there.
   **No check** measures without identity proof after an explicit
   acknowledgement.
6. **Validate dynamic DAQ mapping**, confirm both checkboxes and start. Drag
   signals from **Signal Explorer** (XCP DAQ measurements) into Graphics or
   Numeric Display.

Physical XCP needs an exclusive bench and hardware TX echo; it has not yet
been qualified against a physical TriCore ECU.

The plain **Virtual CAN / CAN FD (demo)** source keeps its fixed fixture
traffic and also hosts the simulated XCP ECU on channel 0.

## Native file dialogs

Studio uses Windows system dialogs and the XDG Desktop Portal on Linux. On Linux, install the file chooser backend for your desktop (for example, `xdg-desktop-portal-gtk` or `xdg-desktop-portal-kde`). Zenity is a fallback. You can also paste paths directly into the fields.

## Build the desktop from source

```sh
cargo run --locked -p canexus-studio --release
```

The egui/Craft application is the only active desktop host. The root workspace includes the headless Core, CLI and desktop package; use `cargo test --locked --workspace --all-targets` to test all three. Headless builds can select `canexus-cli` or `canexus-core` without building the desktop.

## Headless virtual Trace

From a source checkout with the pinned Rust toolchain, run:

```sh
cargo run -p canexus-cli -- virtual-trace
```

The command captures the bundled Classic CAN and CAN FD fixture in RAM and prints tab-separated frames followed by capture, delivery and retention counts. The fixture runs without a display or a physical adapter. Run `canexus-cli --help` for command usage.

## Capture provider capabilities

List the built-in virtual CAN provider without starting capture:

```sh
cargo run --locked -p canexus-cli -- capture-providers
```

Pass `--include-synthetic-ethernet` to include the deterministic synthetic
Ethernet fixture. This command reports fixture capabilities only; it does not
start providers or probe physical devices.

## Headless virtual signal decoding

```sh
cargo run --locked -p canexus-cli -- virtual-signals crates/canexus-cli/tests/fixtures/virtual_signals.dbc 0
```

The command imports up to 16 MiB of UTF-8 or Windows-1252 DBC definitions and decodes matching plain integer signals from the bundled virtual fixture on the requested channel. The TSV output includes the capture event identity, CAN ID, message and signal names, exact raw integer, scaled physical value and unit.

## Headless virtual recording

```sh
cargo run --locked -p canexus-cli -- virtual-record example.pcapng
```

This opt-in command records the bundled Classic CAN and CAN FD fixture to a
new PCAPNG file. It reports the written frame count after the recorder
finalizes the file. The fixture clock starts at the Unix epoch. Use a new
output path to preserve any existing file. If writing or finalization fails,
the command returns an error and may leave an incomplete file at that path.

## Product direction

A standalone Windows/Linux desktop application combining CAN/CAN FD monitoring, analysis, diagnostics, calibration, and automation. The target combines a headless Rust Core, egui desktop UI and Craft components behind a workspace adapter, with typed extension contracts. The [GUI migration ADR](docs/requirements/26-adr-012-egui-craft-ui.md) records the direction and the historical prototype baseline in Git history.

An ECU repository needs only one CANexus project configuration file, named `canexus.toml`, referring to existing ECU resources using paths relative to that file. CANexus-Studio itself and runtime data live outside ECU repositories.

See [modular project persistence](docs/development/DEV-029-modular-objects.md) for optional page, ECU, symbol, metadata, calibration and measurement files.

## Specifications

See [Requirements](docs/requirements/README.md). Requirements are maintained as Markdown files in this repository, **not** GitHub Issues.

This repository and its specifications are in an early design phase. Items marked `Proposed` have not yet been accepted.

## UX/UI design concept

The proposed [UX design system and interactive desktop prototype](docs/design/README.md) cover the CAN Analyzer, Measurement/Calibration, and UDS Diagnostics workflows. The [target egui workspace specification](docs/design/EGUI-WORKSPACE.md) adds the native component catalog and migration acceptance criteria.

## License

CANexus-Studio is licensed under the [MIT License](LICENSE).

## Development through ChatGPT

Implementation progress, task planning, decisions and chat-to-chat handoffs are stored in [development documentation](docs/development/README.md). Start with [current status](docs/development/STATUS.md) and [backlog](docs/development/BACKLOG.md). Substantial work uses feature branches and pull requests. CI is configured for Windows and Linux. The initial code milestone is a virtual-CAN-to-Trace vertical slice.

## Offline CAN script preflight

[Run a trusted script with simulated CAN frames and optional DBC decoding](scripts/examples/preflight/README.md) before a measurement.
