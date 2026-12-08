# Application integration of native plugins

In progress, branch feat/plugin-application-integration. The plugin host,
native ABI 1/2, project requirements and headless panel contract were
integrated together by merging #242 and #260 at 73533d2. Exact combined
candidate a682310 passed Windows/Linux workspace, desktop and hardware
ABI checks. No full requirement status promoted.

## Read-only application CLI

```text
canexus-cli plugins check /absolute/ecu/canexus.toml --root /absolute/installed-plugins --trust-store /absolute/local/trust.json
```

The owner explicitly supplies one to eight absolute package roots and an
optional absolute local approval snapshot. The project cannot choose these
paths or authorize code. Output lists each declared dependency in sorted
order, resolution diagnostics and exact metadata approval/digest. Exit 0
means compatible and approved metadata, not executable integrity or ABI;
1 means missing, incompatible, invalid or unapproved declaration; 2 means
usage, scan, load or local-store failure. No implicit installation, loading,
approval or writing to the checkout. Trust store file reading is bounded and
rejects links/special files; owner-protected ancestors remain an explicit
precondition.

## Nonblocking native panel controller

The native crate's panel_session adapter is an owner-side application
boundary. An explicit unsafe start supplies a preparation closure, approved
image, local trust and protected stage root. Startup, schema query, commands
and teardown run on a controller worker, never on a UI thread. One in-flight
operation and one bounded response; process-wide maximum eight controllers.
A blocked native callback cannot block UI polling or force unlimited new
workers. Dropping the controller disconnects, but cannot terminate hung
in-process native code. Explicit shutdown acknowledges actual teardown.
A snapshot contains owned view descriptions, current rendering tokens and
the bounded deterministic local layout bytes. Only explicit commands invoke
native code. Runtime state and view state are independent. Same Core
workspace/authorization path, including stale token checks and placeholders.
If a local trust file is supplied, refresh before each action; invalid or
missing file removes approval rather than using a stale snapshot.

For now only command-only Kind::Panel plugins are accepted: no service
capabilities, real capture, device or TX grants. The controller's private
service is a no-grant command context, not a second capture owner. The
desktop adapter must fence old project generations, select only declared
plugins, and use machine-local persistence. Actual egui/Craft docking,
multi-plugin orchestration, shared capture owner integration, native TX
and SDK freeze remain separate. Existing XCP/CANopen and active GUI
branches are not modified by the controller/CLI increment.
