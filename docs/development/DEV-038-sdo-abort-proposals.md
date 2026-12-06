# DEV-038 SDO client abort proposals

Active expedited, segmented and block SDO clients can expose at most one explicit outgoing Abort proposal after a correlated server response produces a local protocol failure. The proposal contains the original object and a CiA 301 abort code and remains a proposal only; callers decide whether to transmit it. Existing terminal error data and provenance remain available.

The caller must supply current authorization for the exact route, operation and generation when requesting the proposal. Remote Abort, unrelated or stale traffic, wrong generation, server restart, transport failure, and revocation do not create an outgoing proposal. This does not add retries or transport I/O.

REQ-OPEN-002 and REQ-OPEN-008 remain partial. Physical transmission authorization and device capability checks remain owned by the transmission service.
