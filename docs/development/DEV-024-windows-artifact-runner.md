# DEV-024 Windows installer artifact check

The **Virtual desktop app** workflow runs artifact mode after its existing install, UIA, keyboard, and uninstall checks, using that job's setup executable and `installed-payload.json`. This hosted repeat exercises the runner and its guards on Windows; it does not establish clean-Windows behavior. Use a separate clean Windows VM or disposable profile for the open clean-machine gate. The script does not download artifacts; for the separate check, provide local files extracted from the same successful workflow run:

- `CANexus-Studio-windows-latest`: the `CANexus-Studio-*-windows-x64-setup.exe` installer.
- `CANexus-Studio-payload-windows-latest`: `installed-payload.json`.

Record the Actions run URL and run ID when obtaining both artifacts. The report follows `verify_distribution.py`'s schema: `ok`, `verified_file_count`, `verified_files` entries (`path`, `size`, `sha256`), installer-added `extras`, and `errors`. The runner requires `ok=true`, no errors, a matching file count and the reported `uninsNNN.exe`/`.dat` pair. It prints SHA-256 values for the supplied installer and report; those hashes do not themselves authenticate origin or prove the two files came from one run.

Run from the repository root in 64-bit Windows PowerShell:

```powershell
powershell.exe -NoProfile -File examples/craft-desktop/packaging/test_windows_installer_lifecycle.ps1 `
  -InstallerPath C:\artifacts\CANexus-Studio-0.1.0-windows-x64-setup.exe `
  -PayloadReportPath C:\artifacts\installed-payload.json `
  -TimeoutSeconds 60
```

Artifact mode refuses an existing per-user Inno registration for `CANexusStudio.VirtualDesktop` in either registry view. It creates a unique install directory under the current user's temporary directory, installs silently, compares every reported staged file by size and SHA-256, runs the installed app's real `--smoke`, then uninstalls and checks the reported files and uninstaller pair were removed. The generated uninstaller pair is checked by name and removal; its bytes are not compared to the other installation's report because that data may vary with the install location. On cleanup failure, the script preserves the owned temporary directory for recovery and warns with its path.

Use a clean disposable profile because the app's smoke may create user-local state. The runner does not clean unrelated profile data, prove clean-machine prerequisites, validate installer signatures, or establish that a local result came from an official run. It is an artifact verification procedure; a hosted clean Windows run must execute it before claiming that gate passed. No clean Windows result is recorded by this change.
