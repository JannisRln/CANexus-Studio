# DEV-032 Varying demo traffic

The desktop's virtual capture (Start without hardware) emits four fixture
frames in a 75 ms rotation. Only one frame carries changing values, because
the Trace data filters and the X11/Windows packaging checks depend on the
other payloads.

| Frame | Channel | Payload |
| --- | --- | --- |
| `0x123` Classic | CAN 1 | constant `12 34` (unchanged) |
| `0x1ABCDE` FD, DLC 15 | CAN 2 | 64 bytes, see below |
| `0x456` remote Tx | CAN 1 | unchanged |
| `0x0` | CAN 2 | unchanged |

Bytes of `0x1ABCDE` (little endian, pure functions of the virtual tick in
`examples/craft-desktop/src/demo_traffic.rs`):

| Bytes | Signal | Behaviour |
| --- | --- | --- |
| 0..2 | `FdMuxSel`, `FdTemp` | constant `A5 A5` (mux 165) |
| 2..4 | `FdWord` | 16-bit sine, 20 s period, 0x5000..0xB000 (0.1 V/bit) |
| 4 | `FdCounter` | rolling counter, +1 per frame |
| 5 bit 0 | `FdFlag` | toggles every 4 frames |
| 6 | `FdTriangle` | triangle 0..255, 12 s period |
| 7..64 | - | `A5` |

The varying bytes never form the sequence `12 34`, so the Trace data filter
`12 34` still matches only `0x123`.

`examples/craft-desktop/assets/demo.dbc` describes this traffic and is the
text behind the "Load demo DBC" button in the Signals panel (embedded with
`include_str!`; it can also be loaded from disk). It is not loaded
automatically. Select signals such as `FdWord`, `FdCounter` and `FdTriangle`
to see a non-flat Plot or to build signal triggers.

Verification: `demo_traffic` unit tests check determinism, unchanged
ID/flags/DLC, and decode the generated frames through the core DBC import to
assert that the signals vary.
