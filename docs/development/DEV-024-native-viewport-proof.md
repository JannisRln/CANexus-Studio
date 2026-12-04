# DEV-024 native viewport lifecycle probe

**Status:** isolated feasibility probe; not DEV-022 acceptance and not production floating-window support.

This example checks whether the pinned eframe/egui stack can move one small panel between the root window and a deferred viewport while keeping its model outside either window's UI callback. It is intentionally separate from the application shell, workspace layout persistence, docking adapter and CI workflow. Its observation counter is synthetic UI state, not capture data.

## Build and deterministic state checks

From the repository root, using the pinned Rust toolchain:

```sh
cargo test --locked -p canexus-studio --example native_viewport_proof
cargo build --locked -p canexus-studio --example native_viewport_proof
```

The two unit tests cover the Float → Redock transition while a cloned viewport reference updates the same panel model, and the ViewportClosed → inline fallback transition. They do not simulate an OS window manager.

## Native interaction procedure

Run the built example on each available target. On Linux, test X11 and Wayland separately; on Windows, run from a normal interactive desktop session.

```sh
cargo run --locked -p canexus-studio --example native_viewport_proof
```

1. In the root window, note the observation count and choose **Float Trace panel**. Confirm that a second OS window titled **CANexus Trace panel proof** appears, and that its viewport-class label says `Deferred`.
2. Choose **Add observation** several times in the floating window. Use **Redock panel** there, then float again. Confirm the count is retained across both transitions.
3. Float once more and close the child window with the OS title-bar close control. Confirm the root window remains open and shows the panel inline with the last count.
4. Repeat while moving the child between monitors with different scaling if available. Record OS, compositor, renderer, monitor scales, focus behavior, and whether the child window could be recovered after monitor removal. This example does not automate monitor removal or position recovery.
5. To exercise egui's embedded fallback path explicitly, launch with:

   ```sh
   cargo run --locked -p canexus-studio --example native_viewport_proof -- --embed-viewports
   ```

   Choose **Float Trace panel**. The child content should report `EmbeddedWindow` and the root should identify the embedded fallback; the redock action remains available. This mode is a fallback-path check, not evidence that a compositor supports native floating.

Record a result per platform/backend rather than inferring Windows, X11 or Wayland behavior from a build. No native interaction was performed as part of this source change; the manual procedure remains outstanding.

## Local X11 evidence

On Linux x86_64 with Rust 1.100.0, an isolated 1440 × 900 Xvfb display and a private D-Bus session ran the built example. AT-SPI activated the root controls and X11 window discovery confirmed the independently titled child. Two float and root-redock cycles retained the observation count. A subsequent `WM_DELETE_WINDOW` message to the child restored the inline panel with the same count and kept the original root window open. The forced embedded fallback reported `EmbeddedWindow`, stayed inside the root window and retained the count after redock.

This verifies the local X11 probe scope. Child-window accessibility, Windows and Wayland interaction, mixed-DPI/multi-monitor behavior and production docking acceptance remain open.

## Scope boundary

The panel model uses `Arc<Mutex<_>>` because deferred viewport callbacks require `Send + Sync`; it remains independently owned by the root application. A child close request and the child **Redock panel** action both transition the root presentation back inline. The example detects `ViewportClass::EmbeddedWindow` and labels the fallback explicitly. It does not persist geometry/layout, restore missing monitors, validate DPI transitions, implement Craft docking, or establish accessibility, focus, measurement-lifetime, or product release behavior. Those remain separate DEV-022/024/025 evidence gates.
