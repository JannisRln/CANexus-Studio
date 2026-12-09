# DEV-017: plugin package integrity diagnostics

In Progress — branch `feat/DEV-017-plugin-package-diagnostics`. Independent CLI increment, not a public SDK freeze.

The existing project dependency check validates catalog metadata and exact local
approval. Equal-size changes to a binary do not invalidate that metadata pin.
The native loader still independently verifies the selected bytes before loading.

## Implementation and operator workflow

- `plugins check PROJECT --root ABSOLUTE_DIRECTORY --trust-store ABSOLUTE_FILE --verify-integrity` additionally streams and verifies every declared artifact of each resolved package. An unavailable or unapproved dependency or any integrity failure yields exit 1. Scan/store/usage failures yield 2. Approval and integrity are reported separately; an unapproved but intact package remains a failure.
- `plugins inspect ABSOLUTE_PACKAGE_DIRECTORY` inspects a local source or installed package independently of any project and verifies all declared artifacts. Exit 0 means integrity matches the manifest, not authenticity, local approval, ABI compatibility or permission. Invalid packages yield 1; incorrect usage yields 2.
- Existing metadata-only checks remain unchanged. No code loading, installation,
  trust modification, project writes, dependency updates or additional
  allocations proportional to artifact size. Existing bounded streaming
  verifier is reused; at most 32 project dependencies, four artifacts per
  package, 64 MiB per artifact. Full verification is explicit because it
  may require substantial disk I/O. Run outside the capture/UI hot path.
- Owner-controlled package directories and trust files remain a precondition.
  Verification is a snapshot, not protection against concurrent hostile writers.
  The native activation path continues to require independent exact trust and
  byte preparation. No native sandbox or TX permissions are introduced.

## Traceability and evidence

| Requirement | Implementation | Test | Status |
|---|---|---|---|
| REQ-PLG-002 | CLI manifest/target/fingerprint inspection | plugin_check.rs | Partial; CI pending |
| REQ-PLG-005 | Typed integrity and usage errors, nonzero exit | same-size corrupted artifact, invalid relative path, duplicate flag | Partial; CI pending |
| REQ-PLG-011 | External developer package preflight | intact fake artifact, unapproved and approved project checks, changed bytes | Partial; CI pending |

No local Rust toolchain or Git checkout available. Windows/Linux CI must
verify formatting, Clippy, build and tests before integration. No requirement
promotion; public SDK, independent dynamic panel docking, multi-plugin
activation and shared service/capture integration remain separate.
