# External package inventory and local package operations (experimental)

In progress on feat/protocol-plugin-host / PR #242. This is a proposed
implementation format, **not** a stabilized SDK, trust policy or dynamic ABI.
No XCP or CANopen code, adapters or tests change. No new dependencies.

## Package layout

Each owner-selected install root is outside ECU worktrees and contains one
immediate directory per ID, with one version of that ID per root. There is
no default search path, environment lookup, recursive scan or automatic
installation. Root choice and permissions remain owner/application policy.
A package is flat: plugin.json plus exactly the declared artifact files.

Example plugin.json (illustrative, sizes must match actual files):

```json
{
  "schema_version": 1,
  "id": "example.inspector",
  "version": [1, 2, 3],
  "host_contract": 1,
  "kind": "panel",
  "capabilities": {
    "discover_capture": true,
    "read_capture_health": false
  },
  "actions": [
    {
      "id": "inspect",
      "title": "Inspect",
      "max_request_bytes": 4,
      "max_reply_bytes": 8
    }
  ],
  "artifacts": [
    { "target": "linux-x86_64", "size": 12345 },
    { "target": "windows-x86_64", "size": 12345 }
  ]
}
```

Target names are linux-x86_64, linux-aarch64, windows-x86_64 and
windows-aarch64. The fixed filenames are plugin-<target>.so or
plugin-<target>.dll respectively. No artifact path is taken from metadata.
IDs use lower-case ASCII dotted segments with alphanumeric boundaries,
and exclude Windows device names. Unknown/duplicate JSON fields,
malformed IDs, duplicate action IDs/targets, unknown capabilities, and
oversized fields are rejected. Host contract and package schema are
independently versioned; matching metadata does not verify a binary ABI.

## Discovery and operations

- Explicit absolute existing roots, canonicalized and deduplicated.
  Immediate entries only, maximum 8 roots / 256 entries total including
  reserved staging entries. Root errors, a writer lock or overflow return
  no partial catalog. Invalid entries are retained with structured errors. Stable
  ordering by path; duplicated directory IDs across roots are ambiguous
  even if one is invalid. No automatic version or root preference.
- A project Requirement can resolve one metadata-compatible package by
  version interval, host contract and explicit target. All packages are
  untrusted and inactive; catalog resolution does not register a factory,
  create a service client, or grant anything.
- Manifest limit 64 KiB, at most 64 actions with bounded 64 KiB request
  and response sizes, at most four artifacts of 64 MiB each. Discovery
  checks regular-file type and declared size but never reads binary
  payloads. Symlinks and Windows reparse points are rejected at the
  package directory, manifest and artifact. The root is caller-chosen.
- Local installation copies only declared files from an explicit package
  directory into an existing root. It does not execute content, overwrite
  an existing ID or create directories in a project. A create-new
  cooperative root lock prevents concurrent cooperating mutations; a
  unique reserved stage is populated with bounded copies and validated
  before same-root directory rename. Failures remove only known staged
  files and report a retained stage if cleanup fails. Discovery ignores
  reserved stage names but counts them toward its budget. A present
  lock blocks discovery; a scan is not an atomic snapshot across roots,
  so the owner must serialize changes with resolution and refresh it.
- Uninstall requires an exact ID and expected version, validates the
  package, renames it out of discovery and removes only known files.
  Invalid packages are not automatically deleted. A leftover lock or
  stage after a crash requires explicit owner inspection; no lock stealing,
  archive extraction, recursive deletion, network download or upgrade
  overwrite. File sync and directory rename are not a power-loss
  durability guarantee.

## Security boundary and remaining decisions

These are owner-controlled local filesystem operations, **not** a sandbox
against hostile concurrent writers. Portable std filesystem metadata and
path checks do not eliminate TOCTOU, hard links or malicious ancestor
changes. A future loader needs access-time identity binding, platform
containment, integrity and authenticity checks, dependency resolution,
actual ABI validation, trust approval and safe execution policy. Size
validation is not a cryptographic checksum or signature. Neither a
manifest nor matching platform/contract grants RX/TX or resource access.
The installer is not wired to live runtime ownership and must not be used
to replace/remove a loaded module; no execution path exists here.

## Traceability (partial)

| Requirement | Evidence | Still open |
|---|---|---|
| REQ-PLG-002/005 | Strict external metadata, bounded discovery, duplicate/missing/version/target diagnostics | Actual binary/ABI compatibility |
| REQ-PLG-006 | Resolves existing Requirement against installed package metadata | Portable project TOML schema and loader |
| REQ-PLG-004/007 | No implicit grants, structured per-entry errors | Trust, capability approval, GUI and persistent audit |
| REQ-PLG-010/011 | Experimental package format, reproducible local fixture | Independent external SDK and developer example |
| REQ-PLG-003/008 | No execution or Rust ABI export | Explicit ABI and isolated worker model |
| REQ-NET-014 | No data-path changes | Mandatory network-independent acceptance gate before SDK stabilization |

Run locked workspace CI on Windows/Linux. Tests use non-executable
placeholder bytes, so discovery and package operations cannot accidentally
depend on loading code. Unix symlink and Linux FIFO fixtures are
platform-gated, as is the Windows directory-junction fixture.
No task/requirement is marked Done or Verified.
