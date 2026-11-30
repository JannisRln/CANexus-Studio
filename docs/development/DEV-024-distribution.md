# DEV-024 desktop distribution review

**Review baseline:** upstream main `9b176e5b6d8a9e0ac2a1b1249ff55498b8b0a246` and the open DEV-024 heads through `e625fb52ac0ac14cdcb733841f80b6e5875cf53b`. This review covers the pinned sources and the packaging scripts for the isolated Craft preview.

## Dependency provenance

`examples/craft-desktop` is a separate Cargo workspace. Its locked application graph contains egui and eframe 0.37.0, epaint and the platform renderer crates from the exact `storytold/egui` commit `6d518fc799681571963842f95b55a6b68431b15a`; Craft UI 0.1.0 and its related crates use `storytold/craft-libs` commit `249a41bd9306a1b34330ac94e596a1a8b881378a`; winit uses `storytold/winit` commit `a517b3846ee8457d84ee4975110bfda6797c44dc`. The lockfile also fixes registry checksums. The manifest enables Glow, X11 and Wayland for Linux, and the wgpu DX12 backend for Windows. The Windows CI job exercises the packaged application on Windows. These pins make the reviewed source revisions identifiable, while source identity alone does not establish the distribution terms of every file built from those revisions.

The root workspace remains separate from the preview. `canexus-core` has no dependencies, and `canexus-cli` depends only on Core. Cargo source patches and GUI dependencies exist only in the example manifest. This supports the dependency-isolation gate for the headless crates; production cutover and the public plugin SDK remain later work.

## Notices included by the package builder

`packaging/package.py` calls target-filtered `cargo metadata --locked`, selects resolved target dependencies, copies package-level license, copying, notice and attribution files, includes `epaint_default_fonts` text files, writes a `THIRD-PARTY.txt` inventory, and stages the repository MIT license. The Linux builder puts these files in `/usr/share/doc/canexus-studio`; the Windows builder stages them beside the executable for the installer. Cargo metadata and the lockfile describe dependency records, including target-specific packages, so the metadata inventory must be read as graph evidence rather than a list of files necessarily present in a given binary.

PR #33 adds a pinned source-notice supplement and a smoke fixture with both Trace and Plot dock panels. The supplement maps omitted registry release files to their `.cargo_vcs_info.json` source commits for AccessKit, `clipboard-win`, `gl_generator`, `khronos_api` and `profiling`. The package builder copies those files for specific crate versions. The source revision and version mapping are recorded in `packaging/upstream-notices/README.md` and `UPSTREAM_NOTICE_DIRS` in `packaging/package.py`. CI launches the executables from the extracted Linux package and the installed Windows package. The PR reports a separate local check of the notices.

These steps provide reproducible coverage for files the packager can identify. They do not yet prove that every distributed executable, installer payload, system library, generated file or embedded asset has the required notice. The upstream notice table itself leaves native dependencies and assets for follow-up. Current available CI records establish successful Windows and Linux package builds and native launch smoke tests, not independent inspection of every installed file.

## Platform distribution evidence

The Ubuntu 24.04 amd64 [CI package](https://github.com/JannisRln/CANexus-Studio/actions/runs/46362413795/artifacts/15351032441) from `e625fb5` was downloaded and extracted with `dpkg-deb -x`. It contains the application, one desktop entry, and 520 documentation and license files. The extracted notices include the default fonts and the AccessKit, `gl_generator`, `khronos_api` and `profiling` supplements. The package contains no separate shared-library files. `readelf -d` identifies direct dependencies on `libgcc_s.so.1`, `libm.so.6`, `libc.so.6` and `ld-linux-x86-64.so.2`.

The extracted Linux application completed the capture smoke under Xvfb with software rendering on Debian 13. Loader tracing showed that it opens system GL/GLX including Mesa, X11, XCB and XKBCommon libraries at runtime. CI exercised both X11 and Weston on Ubuntu. The clean Ubuntu result below additionally verifies startup with the declared X11 runtime dependencies on a minimal package install.

A clean `ubuntu:24.04` container first failed to launch the package because winit could not load `libXcursor.so.1`. The preview now declares `libxcursor1`, `libxi6` and `libx11-xcb1`, which its pinned X11 backend loads at startup. After rebuilding, installation with `--no-install-recommends`, notice readability and an unprivileged Xvfb capture of Classic CAN and CAN FD passed in the pinned image. The same smoke is part of package CI. A physical desktop session and additional distributions remain separate checks.

A local rebuild with `umask 077` first failed because `dpkg-deb` requires a searchable control directory. After normalizing archive permissions, the package built successfully under the same umask. The verifier matched all 522 staged payload files by SHA-256 and size after extraction. The extracted application and directories had mode `0755`, and license files had mode `0644`. The preview workflow runs the staged-to-installed comparison and captures executable dependency lists on both platforms.

The Windows workflow installs and starts the [per-user package](https://github.com/JannisRln/CANexus-Studio/actions/runs/46362413795/artifacts/15350489087) with DX12 on a Windows runner. The downloaded installer was inspected as a PE32 installer wrapper. Innoextract 1.9 could not read its setup-loader revision, so it did not yield a local member list. A Windows-side comparison against the staged payload and inspection of the installed executable's imports remain open.

## Open verification items

- Verify installation on minimal supported target systems. Record the installed Windows member list and executable imports, and check that Ubuntu's declared dependencies provide the required runtime libraries.
- Complete a target-specific inventory of all linked native libraries and generated or embedded assets, including default fonts and renderer/window-system components. Match each distributable item to its source, applicable notice and actual package location. Confirm the pinned registry notice supplements remain tied to the versions and source commits in the lockfile.
- Review the full dependency and asset inventory for the chosen release profile before DEV-025 cutover. Do not treat target-filtered metadata, package creation, or a launch smoke as a complete shipped-file audit.
- DEV-024's separate GUI checks remain distinct: run the actual Trace/Plot dock fixture on the tested renderers and platforms, and keep screen-reader/accessibility and floating-window lifecycle claims bounded to their recorded evidence. DEV-022/025/026 retain their respective native docking, cutover and external panel checks.

## Reproduction evidence

The source review used the locked example manifest and lockfile, `packaging/package.py`, the upstream-notice README and mapping in PR #33, plus the workflow jobs on PRs #32 and #33. The `dock_proof` example introduced by PR #33 renders Trace and Plot panels and exits successfully only when both panel bodies are visible. The PR #33 workflow builds all binaries and examples, runs that fixture under X11 and Weston on Linux and under the native Windows renderer, then packages the preview. The exact added commit `e625fb5` changes the workflow to build examples and run this dock fixture on X11 and Wayland; it does not change dependency or packaging contents.

The two [X11 screenshots](https://github.com/JannisRln/CANexus-Studio/actions/runs/46362040260/artifacts/15350229110) from `5ae3417` show the chronological and Fixed views with virtual Classic CAN and CAN FD data. The selected FD frame appears in the Inspector in both images. The Fixed view shows message counts and cycle intervals. The theme buttons and sort indicator display missing glyph boxes at this scale. The captures exercise appearance on one X11 configuration; interactive accessibility and additional scaling factors require separate evidence.

Byte comparison against the Ubuntu executable from `e625fb5` found the exact upstream `Hack-Regular.ttf`, `Ubuntu-Light.ttf` and `egui-icons.ttf` assets embedded from `epaint_default_fonts` at `6d518fc`. The extracted payload includes `Hack-Regular.txt`, `UFL.txt` and `egui-icons.txt`. Neither optional emoji font's exact bytes were present. This verifies three embedded assets in the Linux artifact. The Windows asset inventory and other generated or embedded data need separate verification.
