# DEV-012: Portable generator to runtime binding

**Deadline-fence continuation:** The worker's single result slot has no acknowledgement timestamp. The adapter now requires observation of the exact result strictly before the monotonic deadline; a first observation at or after the deadline fails closed even when the serial matches. Closed or mismatched generations remain session-end failures. Added regressions for first late observation, subsequent dispatch refusal and closed-session results. This deliberately conservative control-plane decision may require a new measurement after a GUI stall; it does not prove that a driver accepted or cancelled a frame. The production host still must invoke the independent central Stop all path and implement acknowledged removal. No local Rust or native tests executed; exact-head CI required.

**Acknowledgement fence / #384:** `MeasurementIdentities::submit` allows only one ordinary interactive request in flight for the entire measurement because the worker exposes only its latest result. `observe` consumes exact acknowledgements once; queue refusal does not establish a pending operation. Timeout or an overwritten result is sticky uncertainty, never implicit success or automatic retry. The future production host must invoke the existing independent central safety path on uncertainty, handle failed scoped Stop without waiting for a normal command slot, and end the measurement before resetting the gate. The adapter does not invoke TX or authorize it itself. This is a library-side integration prerequisite, not a second scheduler or a production UI claim.

**2026-12-12 / #384:** the new native library module `interactive_generator_host` provides bounded measurement-local identity allocation, serial correlation, passive row/status projection and portable clipboard helpers. Its regression target exercises the actual existing compiler and scheduler under separate widget namespaces, missing resource rejection and no implicit dispatch. The remaining production host must instantiate the registry once per measurement, provide verified DBC revisions/logical channel routes, serialize outstanding result-dependent requests and apply explicit commands via the existing `TxLink`. No runtime or project store is duplicated. New tests are unqualified until exact-head CI passes.

The renderer's explicit selected row IDs now have a typed translation into the
existing measurement-scoped InteractiveRuntime. The binding is transient:
the host supplies widget, message and group identities, the live generation,
logical channel routes and current verified DBC definitions. It refuses missing
or aliased identities, disabled selections, unresolved channels, stale/mismatched
DBC definitions and unsupported waveform plans before producing any request.
It does not grant TX permission. The existing worker must perform its usual
service authorization and scheduler admission. Stop/remove requests are scoped
to one widget/message; deletion must await acknowledgement.

The standalone renderer integration test exercises the same portable model and
scheduler, including denial without authority and separate widget identities.
The production workspace adapter still needs registry lifetime management,
route/revision resolution, queue dispatch and result projection. The legacy Send
panel and sequence/trigger paths remain unchanged; no automatic TX or waveform
path has been enabled. This is an interface increment, not a completion claim.
