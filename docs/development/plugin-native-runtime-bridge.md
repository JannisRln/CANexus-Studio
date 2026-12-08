# Native plugin runtime bridge (experimental)

Superseding increment: [native capture ABI 2](plugin-native-capture.md)
adds authorized native capture callbacks to this bridge. ABI 1 stays
command-only; native discovery/health and TX remain unsupported.

In progress on feat/plugin-native-abi-proof / PR #260, stacked on #242.
The experimental native ABI is not changed or stabilized. No XCP, CANopen,
GUI or capture producer changes.

Core host metadata now borrows its project's lifetime rather than
requiring static strings and arrays. Static built-in manifests still work.
The native Definition references an Arc<ArtifactImage>, builds bounded
borrowed action metadata from that exact verified manifest and registers
a disabled factory. No leaked Box, process-global metadata arena, Rust
layout at the native boundary or compiled-in plugin-specific descriptors.

The owner enables and opens through the existing Host. The usual
AppService lease, expiry, project lifetime, bounds, health and diagnostics
are applied before the bridge can invoke native code. CommandBinding
contains borrowed metadata and a non-reused host handle. Stale bindings
cannot invoke another instance.

Each open native instance owns one native thread and staged module.
Only the worker touches Module/Instance; no unsafe Send implementation.
One global 16-worker ceiling includes startup and teardown. Two
rendezvous channels have no backlog; at most one bounded 64 KiB request
and response per synchronous invocation. The host owner must not use a
GUI or capture producer thread. No per-frame serialization or changes to
the acquisition path. All normal close, failed-start and implicit drop
paths join the worker; the slot is held until unloading is complete.

The owner supplies a single Arc<RwLock<Store>> for registration. Before
startup and each native call the worker reads a bounded snapshot and
releases the lock before calling foreign code. Revocation completed
before a new request is checked; an already executing call cannot be
cancelled. Reapproval is explicit. No service grant is inferred from
approval. ABI 1 has no service callbacks, so the bridge rejects all
nonempty declared capabilities at registration. The bridge maps native
errors to a bounded set of host Fault codes, not native messages.

Registration is explicitly unsafe and carries Module::load's trust
contract, including the owner's staging path protection and dependency
trust. Threads are not an OS sandbox, and native code can crash the
process or block a synchronous call/teardown forever. No deadline or
hard containment is claimed. Native worker count is bounded; total
verified image memory and staged-file budget remain owner policy.

The independent DLL/SO fixture is now exercised through actual
Host::register/open/commands/invoke_command/close_all and AppService
project closure. It verifies disabled discovery without staging,
independent native state, live approval revocation, project fencing,
health, stale bindings and staged-file cleanup.

Partial REQ-PLG-003/004/005/007/011 and REQ-CMD-001/006 evidence; actual
native capture and TX/resource APIs, unified command dispatcher, project
configuration, GUI, process isolation and public SDK acceptance remain
open. REQ-NET-014 remains the public SDK stabilization gate.
