# DEV-017: local plugin management and dependency planning

Status: In Progress. Independent management branch based on main de2bab66
(#340). Coordinate the common catalog and measurement owner with #342/#352,
the experimental SDK with #353 and the provider/renderer integration with
#354. Do not edit the protocol engines, desktop main.rs, project_pages.rs or
the shared BACKLOG/STATUS in this branch.

## Contracts

- Keep the existing flat package schema, five roles, SHA-256 verification,
  strict portable IDs, bounded discovery, target selection and owner trust
  pins. Do not infer native ABI compatibility from a manifest or hash.
- Schema 2 may now declare an optional `dependencies` array of at most 32
  records, each with `id`, `minimum` and optional `maximum_exclusive`, using
  the existing ordered three-u16 release version. Omission means no
  dependencies. Old readers reject manifests containing the new field
  rather than ignoring it. No prerelease/build metadata, package download,
  multiple installed versions per ID, dependency solver backtracking, or
  SDK stabilization is introduced.
- `plugin_package::dependencies::plan` takes the existing unique-provider
  resolver and returns a deterministic dependency-first order. The common
  catalog can implement its small `Provider` metadata trait for the existing
  built-in/native provider enum; there is no second registry. Every incoming
  version range is checked, even for an already visited node. A missing,
  duplicated, incompatible or cyclic dependency rejects the complete plan.
- The legacy `Store::prepare` path cannot skip dependency activation:
  packages with declared dependencies are refused until the measurement
  owner consumes a complete plan and enforces the lifecycle/authorization
  contracts. A successful metadata plan is not permission or activation.
- Local installation, compatibility, content integrity, owner approval,
  project declaration, project/session grant and live runtime state are
  separate facts. The CLI reports metadata and optional content integrity,
  not runtime grants or actual activity. Built-in transport/format factories
  and live permissions must be projected from their real common registries.
  Portable project requirements remain ID/range only, never local paths or
  automatic native-code authorization.

## Owner-side operations

Use `canexus-cli plugins --help` for the precise argument forms.

- `list ABSOLUTE_ROOT [--trust-store ABSOLUTE_FILE] [--verify-integrity]`:
  external inventory, role, target/contract metadata, requested
  capabilities, dependencies, exact manifest digest and local approval.
- `install ABSOLUTE_ROOT ABSOLUTE_SOURCE`: existing bounded staging and
  digest verification, no overwrite or approval.
- `update ABSOLUTE_ROOT ABSOLUTE_SOURCE EXPECTED_MANIFEST_SHA256`: require
  the exact previous manifest identity and a strictly newer numeric
  release. Verify all previous and new artifacts; retire the previous
  directory only after staging the new release. On publication failure,
  restore the old directory or retain it and report rollback failure.
- `uninstall ABSOLUTE_ROOT ID MAJOR.MINOR.PATCH EXPECTED_MANIFEST_SHA256`:
  exact version and manifest identity, retire then clean up known files.
- `approve ABSOLUTE_STORE ABSOLUTE_PACKAGE EXPECTED_MANIFEST_SHA256`:
  explicit local owner action, target and host-contract metadata check,
  all-artifact integrity and exact reviewed fingerprint. The owner must
  independently review native code and its dependencies. Use the existing
  Store and Pin, no wildcard/publisher-wide approval or new trust database.
- `trust-list ABSOLUTE_STORE` and
  `revoke ABSOLUTE_STORE ID MAJOR.MINOR.PATCH MANIFEST_SHA256`: view and
  revoke exact pins; revocation targets the current platform and need not
  reopen a removed package. Old pins are never inherited by updates.
- `check PROJECT --root ABSOLUTE_ROOT ...`: existing project diagnostics
  plus transitive dependency plan and separate approval/integrity results.

All roots and store locations are chosen explicitly by the local owner.
Use separate owner-protected directories outside ECU worktrees; on Unix
new trust snapshots are created with mode 0600, Windows uses the protected
directory's inherited access policy. GUI actions must run off the UI
thread and obtain explicit owner confirmation and runtime quiescence.

## Failure and recovery boundaries

Package operations share the existing exclusive cooperative root lock;
trust edits use a separate cooperative lock in the store's parent,
complete baseline bytes and a synced same-directory replacement. No-op
edits preserve exact bytes. Invalid existing stores, external baseline
changes, links/reparse points (including ancestors), conflicting pins and
stale locks fail closed. These checks do not protect against a hostile
process with write access to the owner directories. Native code is not
sandboxed. No operation stops a running measurement or revokes live
runtime grants; the caller must enforce quiescence.

A normal failed update restores the previous directory. A failed
rollback reports the retained previous directory, which must not be
deleted until owner recovery. A process crash or power loss can leave
a stale lock and private stages. Do not steal stale locks automatically;
stop all writers, inspect the retained directories and verify the exact
manifest and all artifact digests before manually recovering the previous
package. Crash-durable journal/recovery, directory fsync across platforms
and hostile-writer TOCTOU resistance are not claimed. A corrupted prior
package is not silently repaired by update; it needs separate recovery.

## Traceability and acceptance

| Requirement | Implementation | Evidence added (not yet executed locally) | Status |
|---|---|---|---|
| REQ-PLG-002/005/006 | Existing manifest/catalog and project requirements; optional dependency ranges and deterministic plan | Diamond graph, version conflict, cycle, missing dependency, invalid range, portable declarations | Partial |
| REQ-PLG-003/004 | Distinct metadata/ABI/trust and explicit local exact pin; dependent single-image preparation denied | Wrong hash, corrupted binary, no approval inheritance, trust edit conflict | Partial |
| REQ-PLG-005/007/011 | CLI package inventory and management; transitive diagnostics | Real subprocess install/list/approve/update/revoke/uninstall, invalid paths/versions, missing/cyclic dependencies | Partial |
| REQ-PLG-012/013/014, ADR-013/014 | Preserve project references and shared workspace ownership | Existing native widget integration belongs to #342/#354; manager GUI and native OS interaction not delivered here | Open |

Additional package tests cover all-target digest validation, stale identity,
cooperative lock contention, linked ancestors on Unix, exact removal and
failure-injected publication/rollback. Store tests cover byte-preserving
no-op, malformed data, concurrent external edits and lock refusal.

No local checkout or cargo/rustfmt is available in this execution
environment. The branch requires exact-head Windows/Linux CI for format,
Clippy, build, and all-target tests; no passing result is claimed before
verification. Keep DEV-017 In Progress and do not promote requirements.

Remaining integration: common catalog of real transport/format/protocol/
panel/automation providers; project-bound resolved dependency activation
and reverse shutdown under the shared service; owner GUI manager backed
by these APIs; real granted-capability/health/active snapshots; safe
runtime quiescence for mutations; crash recovery; actual native ABI
validation and platform GUI acceptance. This branch is an increment, not
completion of the full plugin system.
