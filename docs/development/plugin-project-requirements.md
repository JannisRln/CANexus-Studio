# Portable project plugin requirements (experimental)

In progress, PR #260. Partial REQ-PLG-006, REQ-PLG-005 and
REQ-PROJ-004/005/006. This additive schema-1 extension is a proposed
implementation contract, not a finalized project schema or public SDK.

The only CANexus-specific file in an ECU checkout remains canexus.toml.
Declare installed external plugin dependencies by stable ID:

```toml
schema_version = 1

[project]
name = "Engine ECU"

[plugins."example.echo"]
minimum = [1, 2, 0]
maximum_exclusive = [2, 0, 0]
```

The version range is minimum inclusive and optional maximum exclusive,
three u16 components compared lexicographically. No implicit latest
selection or fallback. At most 32 entries, sorted by ID on canonical
serialization. Dotted IDs are quoted; validation reuses the native package
ID rules. Older projects have an empty collection and serialize unchanged
under the existing canonical policy. Existing older readers report the
new root as unknown and refuse lossy saves through their normal guard.

Invalid IDs, ranges, types or unknown fields reject the affected entry
with InvalidValue diagnostics and block the existing lossy-save guard.
Duplicate TOML keys fail parsing. More than 32 entries or a non-table
plugins section fails schema validation. No path, package root, trust
pin, approval, auto-start, permission or hardware mapping is a shared
project field. This deliberately does not support plugin-specific
configuration or local enabled-state persistence yet.

Project loading is read-only and performs no plugin scanning or activation.
The owner explicitly supplies a Catalog, Target and Store to
PluginRequirements::resolve. Each dependency gets an independent result
(Missing, Duplicate, InvalidPackage, VersionMismatch, ContractMismatch,
UnsupportedTarget or matching metadata with exact-pin approval state).
An approved metadata row is not evidence that the actual binary matches
its digest or conforms to the ABI. PluginRequirements::prepare explicitly
re-resolves one declared ID and delegates artifact revalidation to
Store::prepare. It never grants permissions, writes the checkout, loads
a DLL/SO or silently installs anything. Callers must still respect the
native loader's independent trust and staging contract and aggregate
image limits. The existing native Definition consumes the prepared image
when the owner explicitly registers it.

Tests cover backward-compatible canonical roundtrip, ordering, validation
and lossy-save guard, limits and duplicate declarations, independent
checkout requirements, missing/mismatched/duplicate packages, platform
compatibility, trust revocation and same-length artifact tampering.
No XCP or CANopen modifications. CLI/GUI and atomic editing workflow are
not wired in this increment; active PR #251 owns overlapping project CLI
and resource loader changes. Integration into main and exact-head
Windows/Linux CI are required before Done.
