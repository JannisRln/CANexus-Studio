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

## Desktop manager

The existing desktop toolbar has a Plugins button. Successful project loads provide the exact dependency declarations to the manager, disconnect old sessions and fence late scan results. The owner selects existing absolute package root, local approval file and private stage/state directory outside and separate from the ECU checkout. Explicit scan displays availability, compatible release, exact metadata fingerprint and approval. Activation requires independent trust confirmation, re-resolves the declared dependency and compares the displayed pin before loading; no auto-start. The manager renders actual native panel descriptions and calls commands asynchronously. Multiple independent views of one plugin can be opened, hidden, reopened, removed and saved explicitly. A local snapshot filename is derived from the canonical project-file identity and plugin ID, loaded/saved off the UI thread through atomic temporary-file replacement. No plugin-specific path is interpreted as a filesystem path. A single native plugin session at a time; the manager itself is an egui window, not yet a Craft docking contribution. Shared main/project UI insertions are narrow and layout schema untouched while #251/#247 are active. No XCP/CANopen code changes. Owner creates/protects the directories and approvals independently. No sandbox, timeout kill or automatic state save. Existing UI tests do not exercise an external panel window; dedicated native acceptance remains open.

## Shared live capture service (DEV-017 follow-up)

The native panel controller can borrow the live application's project service
through the internal Rust `ServiceAccess` owner contract. The desktop binds
only to the capture started under the current loaded project; a project
change invalidates that link even if an old capture is still draining.
Capture start and final stop retire existing panel controllers. Reactivation
is explicit, and no permissions are inherited.

The bridge takes the capture-service mutex only for client connection,
validation or dispatch, never across native loading, invocation or teardown.
Host validation runs before and after each command, so replies from retired
clients are discarded and the output buffer is cleared. The shared service
records the plugin client alongside other capture clients. Closing a panel
disconnects only that client; it cannot close the capture project.

The existing command-only manifest restriction remains. With no capture the
controller still uses an isolated no-grant offline service. This does not
yet implement a persistent project-wide service owner, native capture feeds
in the desktop manager, native TX, or SDK stabilization. Untrusted plugins
are not sandboxed. A hung in-process callback remains unkillable; the bounded
worker slots remain in effect. GUI and core regression tests cover service
identity, no inherited grants, stop fencing and late reply rejection.
Windows/Linux workspace and native CI must pass before integration; no local
Rust checks are claimed.
