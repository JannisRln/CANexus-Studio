# Passive measurement preview 0.1 (CXM0)

Owner choice 2026-12-18: trusted C adapter under ADR-011. This proof uses
the existing ABI 1 command signatures and schema-2 package, protocol kind,
no capture flags. Package integrity and explicit host trust precede loading.
A separate host scope decision precedes start. No TX, ECU access, capture
grant or SDK stabilization. Untrusted binaries require isolation outside
this proof. A native callback can block or crash the host. Invoke only from
the trusted worker, never from a capture or GUI thread.

All integers are little endian. Every reply frame starts with ASCII CXM0,
major u8 0, minor u8 1, kind u8, reserved u8 zero, payload length u32 and
lease u64. Total size at most 65536. Reject other versions, trailing data,
unsupported bits, duplicate objects and absent host clock mappings.

* measurement.discover takes no bytes. Kind 1, lease 0. Payload capability
  u8 exactly 1 (passive synthetic), provider string matching the approved
  package, count u16 1..64, then objects. Strings have u8 byte length <=128,
  UTF-8 without controls. IDs use nonempty ASCII alphanumeric or ._-/:.
  Object fields are nonzero ID u32, resource ID, object name, unit string,
  scalar tag u8 and four u64 values (local clock domain, positive nanoseconds
  numerator, positive denominator, uncertainty ns or UINT64_MAX unknown).
  Host assigns project/session, source, channel, artifact and data generation.
  Units are descriptive. Conversion is identity. No cross-clock correlation.
* measurement.start takes a fresh nonzero lease u64. Success returns no bytes.
* measurement.poll takes u16 free record credits 1..256. Zero means no call.
  Kind 2 echoes lease and carries u16 count followed by 32-byte records.
  Fields are object u32, stream sequence u64 from zero, ticks u64, quality
  u8 (valid 0, invalid 1, stale 2, unavailable 3, gap 4), scalar tag u8,
  reserved zero u16, bits u64. Tags 1..5 mean signed two's complement,
  unsigned, binary32 low bits, binary64 and bool 0/1. Nonvalid records
  have zero tag and bits. A malformed batch delivers nothing. A native or
  wire error fences polling. Downstream loss must be accounted separately.
* measurement.cancel takes the active lease u64. Fence host delivery before
  native cancellation. Success returns no bytes. Revocation rejects further
  invocations, including cancel, while destroy remains available. Close and
  remove host routes on disconnect, cancellation and revocation. Never reuse
  retired source generations. Native statuses follow canexus_plugin.h.

Build independently with python sdk/native/build.py measurement ABSOLUTE_ROOT/measurement.
Set CANEXUS_SDK_PACKAGES to ABSOLUTE_ROOT and run
`cargo test --locked -p canexus-plugin-native --test sdk_preview measurement_preview -- --ignored`.
The SDK preview workflow builds the fixture on Windows and Linux. The
production AppService permission binding, worker scheduling and automatic
retirement of service routes are still integration gates.
