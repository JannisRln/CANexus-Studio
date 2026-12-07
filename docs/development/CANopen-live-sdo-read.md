# Live CANopen SDO read operation

**Owner:** `feat/canopen-live-read-core`; in progress, independent headless increment.
Based on main `8431085`. Reuses integrated #108/#123 (monitoring), #130/#131/#152
(dictionary and EDS/DCF), #136 (SDO state machines), #239 (headless tools) and
#249 (central scheduler owner/host). Does not modify #244 or #247.
The active desktop worker connection remains blocked on integration of both
#244 (adapter-queue withdrawal) and #247 (Network Explorer).

## API and worker contract

`canopen::tools::live_read::ReadPlan` snapshots an explicit endpoint
(source, logical channel, node, operation generation), index/subindex and
optional EDS/DCF scalar type. Manual reads never guess a datatype. Described
reads reject index zero, absent entries, write-only objects and mismatched
node bindings. A readable object does not need a default or configured
value. Unsupported scalar metadata allows only raw-byte interpretation.
Descriptions do not grant transmission permission or establish device identity.
A worker with an explicitly bound description must use described selection;
manual raw selection is not a fallback for a known write-only entry.

`start` registers an ordinary upload through the existing `Host`, without
polling it or opening an adapter. The caller supplies existing `Live` and
`TxAuthorization`. A returned `ReadOperation` is inspected only against
the same measurement-owned host. No upload is reported complete before
actual confirmation and a matching final response. The result borrows
raw bytes and includes original completion evidence. Unknown expedited
length and malformed/incompatible scalar values are distinct from typed
success; neither the EDS default nor a guessed length is substituted.

`start_after_drain` forwards terminal-route replacement to the existing host,
requiring an externally established transport fence and strictly newer
operation generation. Queue withdrawal alone is not proof of this fence.
The desktop integration must not assign late physical RX to a new epoch by
simply inspecting the current operation slot. Where no safe reuse fence
can be established, retain the terminal reservation and refuse reuse.

The next worker increment must:

- Bind read commands to the exact capture-session generation and explicitly
  selected CANopen source/channel/node; reject stale GUI selections.
- Verify heartbeat freshness, capability, configured default SDO route,
  current explicit arm and physical-channel confirmation on admission and
  every drive/dispatch/report/RX. Reject competing reservations across
  protocol owners and generic TX, including already submitted route work.
- Route **all** scheduler emissions through the owner before adapter
  dispatch. A rejected reserved emission must not fall through. Use the
  authoritative scheduler pending set and #244 queue withdrawal on every
  cancellation. Do not recall driver-accepted or already claimed frames
  by assumption.
- Route actual TX outcomes once; distinguish driver admission from a
  physical TX echo where required. Preserve original RX provenance, and
  fail closed on capture loss, adapter fault, disconnect, stop or revoked
  authorization. Never invent confirmation, automatically arm or retry.
- Keep the bounded host and operation state on the capture worker; present
  coalesced, generation-tagged result snapshots to the UI without blocking.
  Keep typed interpretation failure separate from transport completion.
  Integrate a bounded audit and show the unknown-length status explicitly.
- Respect #242/#260 plugin contracts; native plugin TX is not implemented
  and must not become a second path. No block transfer, SDO write, active
  scan, NMT transmission, project persistence or physical qualification
  is part of this headless increment.

## Traceability and verification

| Requirement | Increment | Test evidence requested |
| --- | --- | --- |
| REQ-OPEN-002/006/007/008 | Shared manual/EDS-backed SDO read selection and result view | Address/access/node validation, raw fallback, expedited and segmented reads, scalar decoding |
| REQ-TX-001/007/008/009/010 | Existing scheduler host only, explicit authorization, original completion evidence | No emission on registration, missing permissions, physical confirmation, early RX, abort, timeout, capture loss and central stop, fenced virtual replacement |
| ADR-012 | Headless toolkit-neutral API | Existing Windows/Linux workspace CI; no GUI changes |

Eight new integration tests in `canopen_live_read.rs` use the real
scheduler and host with synthetic responses. They do not execute hardware,
and the virtual route replacement test does not prove a physical fence.
Local toolchain unavailable. Initial hosted Rustfmt failed; its diagnostics
were applied in subsequent commits. Exact-head Rustfmt, Clippy, build and
test evidence remain required. No requirement or backlog status promotion.
