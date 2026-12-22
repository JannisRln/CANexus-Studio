# CANopen diagnostic history increment

Status: In Progress. Branch `feat/canopen-event-history`, based on
`0d0f7851`. REQ-OPEN-006/007 and passive REQ-OPEN-001/002 scope.

Two independent, preallocated rings per captured channel retain 128 EMCY and
512 default SDO candidate observations. Malformed candidates and local TX
remain identifiable; neither implies a device response. Eviction counters
are separate from upstream loss. Original raw event identity, timestamp,
direction and payload are preserved. Publish immutable Arc slices only
when changed at the existing snapshot cadence; no extra receiver or TX.
History is session-local and resets on the next capture.

Update 2026-12-22 (DEV-DEC-069): the CANopen Monitor widget is removed. The
Network Explorer shows these histories per node, per channel and, under
**All channels**, for the whole network. The next paragraph is historical.

Both independent CANopen Monitor widgets and Network Explorer expose Nodes,
EMCY history and SDO history tabs. Each tab has independent per-widget
channel, node, direction, error and delivery-order filters. Render visible
rows only, grouped by channel, with original clock metadata in tooltips.
Capture faults/loss remain explicit; history is raw frame evidence and not
verified SDO completion or durable configuration.

Tests cover separate capacity, immutable snapshot sharing, route isolation,
malformed/abort evidence, local TX distinction, stop/loss retention and
independent filter state. Workspace and native desktop CI required. Local
Rust tooling unavailable. Physical NMT is deferred because #320 changes
capture/authorization; no shared TX, project configuration or layout file
changes in this increment. Remaining: terminal transfer history, replay,
custom COB-IDs, global device bindings and physical management.
