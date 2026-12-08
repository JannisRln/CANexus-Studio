# Experimental plugin package integrity and local trust

Status: in progress, PR #242. This is a proposed internal implementation
decision, not an accepted public ABI, signature policy or SDK freeze.
XCP/CANopen and the measurement data plane are unchanged.

## Identity and integrity

Manifest schema 2 supersedes the unpublished schema 1. Each artifact
requires a canonical 64-character lowercase SHA-256 digest. Missing,
malformed or unsupported metadata is rejected. Manifest identity hashes
the exact UTF-8 bytes, not a normalized JSON representation. Changing even
whitespace changes that identity and requires explicit reapproval.

Use RustCrypto sha2 0.10.9, pinned in Cargo.lock. No bespoke hash algorithm.
Discovery still reads only bounded manifest metadata and file attributes;
it does not hash every installed binary at launch. Local installation
hashes all staged artifacts in 16 KiB streaming chunks before publication,
so same-length corruption is detected and failed stages are cleaned.
Explicit integrity verification hashes every declared artifact against the
previously observed manifest. The underlying filesystem can still change
after verification.

## Owner policy

The experimental default is deny-by-default, per-machine content pins,
not automatic trust in an installed package or its self-declared hash.
A pin contains exact plugin ID, version, target and manifest SHA-256.
The manifest in turn binds all artifact sizes, hashes, capabilities and
action descriptors. The owner must compare a candidate with independently
trusted release evidence or explicitly review it before approving. No
wildcard or inherited approval; one fingerprint per ID/version/target
until explicitly revoked. Separate target approvals are required.
A matching pin does not grant application-service permissions.

The Store has at most 256 pins; a deterministic strict JSON snapshot
(schema 1, maximum 128 KiB) can be encoded/decoded for owner-controlled
machine-local storage. Duplicate/conflicting/invalid approvals reject the
entire snapshot. No automatic files, trust import from ECU projects,
network download, signing keys, publisher verification, revocation
service, or policy persistence integration. The caller must protect the
snapshot against local modification; it is not itself authenticated.

## Access-time preparation

Store::prepare first checks project version requirements, host contract,
target and exact owner pin. It reinspects the package and reads only the
selected artifact, bounded to its declared size plus one. It verifies
SHA-256 on those same bytes, rechecks manifest identity and returns an
immutable owned ArtifactImage (at most 64 MiB) rather than a mutable
filesystem path. It never loads DLLs/SOs or starts a process. A change to
the original file after preparation cannot substitute bytes in that
image. Retained images are not execution tokens; a future loader must
recheck approval before use, bind the verified bytes to the actual loaded
image, validate ABI, handle dependency libraries and manage running
instance revocation. No concurrent-hostile-filesystem sandbox is claimed.

## Remaining architecture gates

- REQ-PLG-002/005/004: cryptographic consistency, exact content pin and
  structured diagnostics demonstrated by generic package tests; publisher
  signatures, protected storage and GUI approval flow are still open.
- REQ-PLG-003/008: explicit ABI and isolated worker model remain open;
  native code must not be loaded on the basis of metadata alone.
- REQ-PLG-010/011 and REQ-NET-014: public SDK, independent reference
  plugin and mandatory network architecture gate still open.

Run the locked Windows/Linux workspace CI; known-answer SHA-256, same-size
tampering, exact metadata/version/target pinning, immutable bytes,
revocation, conflicting approvals and strict deterministic snapshot
fixtures are added. No acceptance or Done claim until verification and
integration.
