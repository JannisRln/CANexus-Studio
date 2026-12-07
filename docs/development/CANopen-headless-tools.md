# CANopen headless tools

In progress on feat/canopen-headless-tools. Implements an independent user-facing increment of REQ-OPEN-002/003/004/007/008 without altering requirement status or the active project containment work.

- `canexus-cli canopen inspect FILE.eds [--node N]`: bounded direct-file import, object metadata and selected values, semantic diagnostics; unsupported types remain visible as warnings, invalid values/lists return exit 1.
- `canexus-cli canopen pdo FILE.eds --node N --kind tx --number 1 --data 0102`: compile the explicitly described mapping, show slots and optionally decode a supplied Classic CAN payload. EDS defaults/DCF values are not live configuration.
- `canexus-cli canopen simulate FILE.eds --node N --object 2000:0 --write 123`: initialize a single typed virtual scalar from the description, SDO upload, validate requested range/access, SDO download, independent upload verification. Only a fresh in-memory device is modified; no project resource or hardware writes. DCF commissioning identity is checked by the importer. Fault modes disconnect/lost-ack return failure without verified success.
- Paths are explicit CLI arguments, not automatically opened project references. Project loader integration awaits the active DEV-029 containment work. No implicit scans or physical TX. Native GUI, central authorization and real devices remain outside this increment.

Exit 0 success, 1 resource/validation/protocol failure, 2 argument error. Names and raw properties use escaped debug output. Core and process-level tests required on Windows/Linux. No local Rust compiler is available in this chat environment.
