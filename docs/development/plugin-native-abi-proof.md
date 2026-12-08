# Experimental trusted native plugin ABI proof

Superseding increment: [native capture ABI 2](plugin-native-capture.md)
adds an optional receive capability. The original ABI 1 proof below
remains the command-only compatibility baseline.

Status: in progress, branch feat/plugin-native-abi-proof, stacked on
PR #242 at 34d49cd (host contract revision 2). This is a **proposal/proof**,
not a stable public SDK or production activation policy. No XCP, CANopen,
GUI, hardware, or typed measurement data-path changes.

## Native boundary

The separate canexus-plugin-native crate is the only new unsafe boundary.
The core remains unsafe-code-forbidden. Existing libloading 0.8.9 is
reused. The experimental ABI is C calling convention, fixed-width
integers, opaque nonzero u64 instance handles, and caller-owned byte
buffers. No Rust ABI, shared allocator, callbacks, device access, or
toolkit-specific types cross the boundary. The five symbols are declared
in crates/canexus-plugin-native/include/canexus_plugin_abi_v1.h.

- cx_plugin_abi_version returns exactly 1; negotiate before calling
  descriptor or lifecycle methods. ABI revision is independent of the
  package schema and the internal host contract.
- cx_plugin_descriptor writes the following exact, length-prefixed
  metadata bytes. Integers are little-endian; strings are a u16 byte
  length followed by UTF-8 bytes: ID, three u16 version components,
  u16 host contract, u8 kind (protocol 1, transport 2, format 3, panel
  4, automation 5), u8 capabilities (bit 0 discovery, bit 1 health,
  bit 2 receive capture), u16 action count, then each action in manifest
  order (ID string, title string, u32 maximum request and u32 maximum
  reply). Artifact hashes are excluded to avoid a self-referential digest.
  The host compares every descriptor byte with the verified manifest.
- cx_plugin_create writes a unique nonzero handle on success.
  cx_plugin_invoke accepts an action ID and request, writes only
  within the host reply capacity, and returns bytes written through
  the out-pointer. cx_plugin_destroy retires one instance. All except
  abi_version return zero on success, otherwise a plugin-defined code.
  No retained pointers, unwinding, or execution after unload.
- The prototype rejects any requested AppService capability before
  loading; it proves only pure plugin-local actions. It checks bounds,
  current pin approval and handle validity before every action. Wrong
  descriptor/ABI/missing symbols fail before instance creation.
  Duplicate/zero handles, invalid reply length and failed teardown poison
  further use. Maximum 16 live instances/module; library outlives each
  instance by Rust borrowing. Explicit close reports failure; Drop
  attempts cleanup, including forgotten handles. No independent execution
  deadline or panic containment.

## Trust and actual loading

An owner-approved ArtifactImage holds the exact verified bytes and
manifest. Module::load is explicitly unsafe: a hash pin does not imply
trust in native code or dependencies. The caller must independently
trust the implementation and uphold the ABI and private-root contract.
The host checks current target, pin and supported capabilities; stages
only the verified bytes in a unique owner-controlled directory, compares
staged bytes against the image and loads the absolute staged file. It
does not reopen the source package. Linux uses RTLD_NOW | RTLD_LOCAL;
Windows restricts normal DLL lookup to the private directory and
System32. These flags are not isolation or dependency integrity proof.
Unix checks owner-only mode on the root; Windows ACL and ancestor
protection remain caller obligations. No automatic discovery/load or
project writes. Stages are removed best effort after library unload;
retained stages after failure/crash require owner inspection.

Native initializers execute **before** the ABI version function. Malicious
or buggy trusted native code can corrupt memory, block or crash the host,
bypass service restrictions and perform OS operations. No OS sandbox is
claimed. A future production decision must address process isolation,
dependency binding, secure local storage, auditing, runtime revocation
and resource budgets. No automatic activation from a package or project.

## Independent proof

The integration tests compile tests/fixtures/echo.rs as a standalone
cdylib with rustc, without linking the CANexus core or native host crate.
They package the result with SHA-256, explicitly approve it, verify and
load the actual DLL/SO, invoke independent instances, check bounds and
revocation, close/unload and check staged-file cleanup. Alternate fixture
builds cover incompatible ABI, missing symbol, mismatched descriptor
and an invalid reply length. This is an experimental control-plane ABI,
not an external protocol/data-plane SDK acceptance proof.

REQ-PLG-003/005/011: experimental version and actual native ABI evidence
pending Windows/Linux CI. REQ-PLG-004/008/009/012-014: service
capabilities, isolation, GUI integration and lifecycle acceptance remain
open. REQ-PLG-010 and REQ-NET-014 remain gated by DEV-033. Do not mark
requirements Verified or freeze the ABI on the basis of this proof.
