//! Single-outstanding-request UDS client state machine.
//!
//! The client proposes request bytes, never sends them. The owner transmits
//! the bytes (for example through ISO-TP), calls [`Client::confirm_sent`] at
//! the observed TX completion time and feeds complete response messages to
//! [`Client::on_message`]. Deadlines are evaluated only against caller-supplied
//! monotonic time, so call [`Client::tick`] at deadline boundaries.

use std::time::Duration;

use super::codec::{decode_response, CodecError, Nrc, Request, Response, SessionType};
use super::DEFAULT_MAX_PAYLOAD;

/// Explicit permission to produce requests (REQ-DIAG-006).
///
/// A request is refused unless the authorization covers its service class.
/// Constructing one is a deliberate act by the owner of the diagnostic link;
/// nothing in this module creates it implicitly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Authorization {
    allow_state_changing: bool,
    allow_raw: bool,
}

impl Authorization {
    /// Read-only access: switching to the default session, TesterPresent, DID
    /// read and DTC read. Any other session needs `with_state_changing`.
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            allow_state_changing: false,
            allow_raw: false,
        }
    }

    /// Adds non-default sessions, WriteDataByIdentifier, SecurityAccess,
    /// RoutineControl, ECUReset and ClearDiagnosticInformation.
    #[must_use]
    pub const fn with_state_changing(mut self) -> Self {
        self.allow_state_changing = true;
        self
    }

    /// Adds unmodelled raw services.
    #[must_use]
    pub const fn with_raw(mut self) -> Self {
        self.allow_raw = true;
        self
    }

    /// Reports whether the request class is covered.
    #[must_use]
    pub fn permits(&self, request: &Request) -> bool {
        match request {
            Request::SessionControl { session, .. } => {
                *session == SessionType::Default || self.allow_state_changing
            }
            Request::TesterPresent { .. }
            | Request::ReadDataByIdentifier { .. }
            | Request::ReadDtcInformation(_) => true,
            Request::WriteDataByIdentifier { .. }
            | Request::SecurityAccessRequestSeed { .. }
            | Request::SecurityAccessSendKey { .. }
            | Request::RoutineControl { .. }
            | Request::EcuReset { .. }
            | Request::ClearDiagnosticInformation { .. } => self.allow_state_changing,
            Request::Raw { .. } => self.allow_raw,
        }
    }
}

/// Client timing and bounds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientConfig {
    /// Maximum time from confirmed TX to the first response.
    pub p2: Duration,
    /// Maximum time after each NRC 0x78 to the next response.
    pub p2_star: Duration,
    /// Maximum time from proposal to TX confirmation.
    pub confirmation_timeout: Duration,
    /// Maximum accepted NRC 0x78 messages per request.
    pub max_pending: u8,
    /// Maximum request and response message size.
    pub max_payload: usize,
    /// Known DID lengths, needed to split multi-DID responses.
    pub did_lengths: Vec<(u16, usize)>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            p2: Duration::from_millis(50),
            p2_star: Duration::from_millis(5000),
            confirmation_timeout: Duration::from_millis(100),
            max_pending: 16,
            max_payload: DEFAULT_MAX_PAYLOAD,
            did_lengths: Vec::new(),
        }
    }
}

/// Request or response failure. Every error ends the outstanding request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UdsError {
    InvalidConfig,
    NotAuthorized {
        sid: u8,
    },
    /// Another request is still outstanding.
    Busy,
    Encode(CodecError),
    /// No transmission confirmation in time.
    ConfirmationTimeout,
    /// No response within P2.
    P2Timeout,
    /// No response within P2* after responsePending.
    P2StarTimeout,
    /// The opt-in absolute deadline for the whole request was reached.
    TransactionTimeout,
    /// More NRC 0x78 than `max_pending`.
    PendingLimit,
    /// Response SID or negative-response target differs from the request.
    Mismatch {
        expected_sid: u8,
        raw: Vec<u8>,
    },
    /// Response could not be decoded; raw bytes retained.
    Malformed {
        error: CodecError,
        raw: Vec<u8>,
    },
    ResponseTooLong {
        len: usize,
        max: usize,
    },
    ClockRegressed,
    NoRequest,
    /// Confirmation arrived in the wrong phase.
    UnexpectedConfirmation,
    Cancelled,
}

/// Request bytes to transmit. Not transmitted until the owner confirms.
///
/// `Debug` redacts the bytes of SecurityAccess requests (SID 0x27). The
/// buffer is a plain `Vec` and is not wiped on drop.
#[derive(Clone, Eq, PartialEq)]
pub struct Proposal {
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for Proposal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("Proposal");
        if self.bytes.first() == Some(&super::codec::sid::SECURITY_ACCESS) {
            d.field("bytes", &format_args!("<redacted>"));
        } else {
            d.field("bytes", &self.bytes);
        }
        d.finish()
    }
}

/// Finished request with raw bytes and decoded form together (REQ-DIAG-004).
///
/// `Debug` redacts the raw bytes of SecurityAccess exchanges (SID 0x27) so
/// seeds and keys do not reach logs. The byte buffers are plain `Vec`s and
/// are not wiped on drop.
#[derive(Clone, Eq, PartialEq)]
pub struct Completed {
    pub request: Request,
    pub request_bytes: Vec<u8>,
    /// Final response bytes; empty when a positive response was suppressed.
    pub response_bytes: Vec<u8>,
    /// Decoded final response; `None` when a positive response was suppressed.
    pub response: Option<Response>,
    /// Number of NRC 0x78 messages seen.
    pub pending_count: u8,
    /// Time from confirmed TX to completion.
    pub elapsed: Duration,
}

impl std::fmt::Debug for Completed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secret = self.request.sid() == super::codec::sid::SECURITY_ACCESS;
        let mut d = f.debug_struct("Completed");
        d.field("request", &self.request);
        if secret {
            d.field("request_bytes", &format_args!("<redacted>"));
            d.field("response_bytes", &format_args!("<redacted>"));
        } else {
            d.field("request_bytes", &self.request_bytes);
            d.field("response_bytes", &self.response_bytes);
        }
        d.field("response", &self.response)
            .field("pending_count", &self.pending_count)
            .field("elapsed", &self.elapsed)
            .finish()
    }
}

/// P2 and P2* announced by a DiagnosticSessionControl positive response.
///
/// Units after parsing: both are [`Duration`]s. On the wire P2 is in ms and
/// P2* in units of 10 ms; the codec already converted them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionTiming {
    pub p2: Duration,
    pub p2_star: Duration,
}

/// Bounds applied before server-announced timing is adopted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimingLimits {
    pub min_p2: Duration,
    pub max_p2: Duration,
    pub min_p2_star: Duration,
    pub max_p2_star: Duration,
}

impl Default for TimingLimits {
    fn default() -> Self {
        Self {
            min_p2: Duration::from_millis(1),
            max_p2: Duration::from_secs(5),
            min_p2_star: Duration::from_millis(10),
            max_p2_star: Duration::from_secs(60),
        }
    }
}

impl SessionTiming {
    /// Clamps into `limits`; P2* is additionally raised to at least P2.
    #[must_use]
    pub fn clamped(self, limits: &TimingLimits) -> Self {
        let p2 = self.p2.clamp(
            limits.min_p2.min(limits.max_p2),
            limits.max_p2.max(limits.min_p2),
        );
        let p2_star = self
            .p2_star
            .clamp(
                limits.min_p2_star.min(limits.max_p2_star),
                limits.max_p2_star.max(limits.min_p2_star),
            )
            .max(p2);
        Self { p2, p2_star }
    }
}

impl Completed {
    /// Timing announced by a positive session-control response, if any.
    #[must_use]
    pub fn session_timing(&self) -> Option<SessionTiming> {
        match &self.response {
            Some(Response::SessionControl { p2, p2_star, .. }) => Some(SessionTiming {
                p2: *p2,
                p2_star: *p2_star,
            }),
            _ => None,
        }
    }

    /// True for a positive response or a suppressed positive response.
    #[must_use]
    pub fn is_positive(&self) -> bool {
        !matches!(self.response, Some(Response::Negative { .. }))
    }
}

/// Externally visible phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    WaitingConfirmation,
    /// Waiting for a response until `deadline`.
    WaitingResponse {
        deadline: Duration,
        pending: u8,
    },
}

/// Result of a time-only advance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Tick {
    Idle,
    Waiting { deadline: Duration },
    Done(Completed),
}

#[derive(Clone, Copy)]
enum Phase {
    Idle,
    Confirm {
        deadline: Duration,
    },
    Response {
        started: Duration,
        deadline: Duration,
        transfer_started: bool,
    },
}

/// UDS client. One request may be outstanding at a time.
pub struct Client {
    config: ClientConfig,
    phase: Phase,
    active: Option<(Request, Vec<u8>)>,
    pending: u8,
    last_time: Duration,
    transaction_deadline: Option<Duration>,
}

impl Client {
    /// Validates the configuration.
    pub fn new(config: ClientConfig, now: Duration) -> Result<Self, UdsError> {
        if config.p2.is_zero()
            || config.p2_star.is_zero()
            || config.confirmation_timeout.is_zero()
            || config.max_payload == 0
        {
            return Err(UdsError::InvalidConfig);
        }
        Ok(Self {
            config,
            phase: Phase::Idle,
            active: None,
            pending: 0,
            last_time: now,
            transaction_deadline: None,
        })
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Opt-in: adopts the server-announced timing after clamping it to
    /// `limits`. Never called implicitly. Only allowed while idle so a
    /// running request keeps its deadlines. Returns the applied values.
    pub fn apply_session_timing(
        &mut self,
        timing: SessionTiming,
        limits: &TimingLimits,
    ) -> Result<SessionTiming, UdsError> {
        if !matches!(self.phase, Phase::Idle) {
            return Err(UdsError::Busy);
        }
        let applied = timing.clamped(limits);
        if applied.p2.is_zero() || applied.p2_star.is_zero() {
            return Err(UdsError::InvalidConfig);
        }
        self.config.p2 = applied.p2;
        self.config.p2_star = applied.p2_star;
        Ok(applied)
    }

    /// Reports the phase without advancing time.
    #[must_use]
    pub fn status(&self) -> Status {
        match self.phase {
            Phase::Idle => Status::Idle,
            Phase::Confirm { .. } => Status::WaitingConfirmation,
            Phase::Response { deadline, .. } => Status::WaitingResponse {
                deadline: self.effective_deadline(deadline),
                pending: self.pending,
            },
        }
    }

    fn finish(&mut self) -> Option<(Request, Vec<u8>)> {
        self.phase = Phase::Idle;
        self.pending = 0;
        self.transaction_deadline = None;
        self.active.take()
    }

    fn effective_deadline(&self, phase_deadline: Duration) -> Duration {
        self.transaction_deadline
            .map_or(phase_deadline, |limit| phase_deadline.min(limit))
    }

    fn fail<T>(&mut self, error: UdsError) -> Result<T, UdsError> {
        self.finish();
        Err(error)
    }

    fn advance(&mut self, now: Duration) -> Result<(), UdsError> {
        if now < self.last_time {
            return self.fail(UdsError::ClockRegressed);
        }
        self.last_time = now;
        if self
            .transaction_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return self.fail(UdsError::TransactionTimeout);
        }
        match self.phase {
            Phase::Confirm { deadline } if now >= deadline => {
                self.fail(UdsError::ConfirmationTimeout)
            }
            Phase::Response { deadline, .. } if now >= deadline => {
                let error = if self.pending == 0 {
                    UdsError::P2Timeout
                } else {
                    UdsError::P2StarTimeout
                };
                self.fail(error)
            }
            _ => Ok(()),
        }
    }

    /// Starts a request. Requires an authorization that covers it.
    ///
    /// Checks authorization first, then busy state, then encoding. The
    /// returned bytes are a proposal only.
    pub fn begin(
        &mut self,
        authorization: &Authorization,
        request: Request,
        now: Duration,
    ) -> Result<Proposal, UdsError> {
        self.begin_inner(authorization, request, now, None)
    }

    /// Starts a request with an opt-in absolute deadline measured from `now`.
    /// This finite timeout covers transmission confirmation, response waits,
    /// pending NRCs, and any owner-reported segmented response transfer.
    /// Expiry is inclusive and wins ties with phase deadlines, including a
    /// suppressed-positive completion. Existing [`Client::begin`] remains
    /// governed only by P2/P2* and confirmation timing.
    pub fn begin_with_timeout(
        &mut self,
        authorization: &Authorization,
        request: Request,
        now: Duration,
        timeout: Duration,
    ) -> Result<Proposal, UdsError> {
        if timeout.is_zero() {
            return Err(UdsError::InvalidConfig);
        }
        self.begin_inner(
            authorization,
            request,
            now,
            Some(now.saturating_add(timeout)),
        )
    }

    fn begin_inner(
        &mut self,
        authorization: &Authorization,
        request: Request,
        now: Duration,
        transaction_deadline: Option<Duration>,
    ) -> Result<Proposal, UdsError> {
        if !authorization.permits(&request) {
            return Err(UdsError::NotAuthorized { sid: request.sid() });
        }
        if !matches!(self.phase, Phase::Idle) {
            return Err(UdsError::Busy);
        }
        if now < self.last_time {
            return Err(UdsError::ClockRegressed);
        }
        let bytes = request
            .encode(self.config.max_payload)
            .map_err(UdsError::Encode)?;
        self.last_time = now;
        self.transaction_deadline = transaction_deadline;
        self.phase = Phase::Confirm {
            deadline: now.saturating_add(self.config.confirmation_timeout),
        };
        self.active = Some((request, bytes.clone()));
        Ok(Proposal { bytes })
    }

    /// Confirms actual transmission; P2 is measured from `now`.
    pub fn confirm_sent(&mut self, now: Duration) -> Result<(), UdsError> {
        if matches!(self.phase, Phase::Idle) {
            return Err(UdsError::NoRequest);
        }
        self.advance(now)?;
        if !matches!(self.phase, Phase::Confirm { .. }) {
            return Err(UdsError::UnexpectedConfirmation);
        }
        self.phase = Phase::Response {
            started: now,
            deadline: now.saturating_add(self.config.p2),
            transfer_started: false,
        };
        Ok(())
    }

    /// Abandons the outstanding request. Returns whether one existed.
    pub fn cancel(&mut self) -> bool {
        self.finish().is_some()
    }

    /// Advances time. A suppressed-positive request completes at its P2
    /// deadline without a response; any other expiry is a timeout error.
    pub fn tick(&mut self, now: Duration) -> Result<Tick, UdsError> {
        match self.phase {
            Phase::Idle => {
                if now < self.last_time {
                    return Err(UdsError::ClockRegressed);
                }
                self.last_time = now;
                return Ok(Tick::Idle);
            }
            Phase::Response {
                started, deadline, ..
            } if now >= deadline
                && now >= self.last_time
                && self.transaction_deadline.is_none_or(|limit| now < limit) =>
            {
                if let Some((request, _)) = &self.active {
                    if request.suppresses_positive_response() && self.pending == 0 {
                        self.last_time = now;
                        let pending = self.pending;
                        let (request, request_bytes) = self.finish().unwrap_or_default_pair();
                        return Ok(Tick::Done(Completed {
                            request,
                            request_bytes,
                            response_bytes: Vec::new(),
                            response: None,
                            pending_count: pending,
                            elapsed: now.saturating_sub(started),
                        }));
                    }
                }
            }
            _ => {}
        }
        self.advance(now)?;
        match self.phase {
            Phase::Response { deadline, .. } | Phase::Confirm { deadline } => Ok(Tick::Waiting {
                deadline: self.effective_deadline(deadline),
            }),
            Phase::Idle => Ok(Tick::Idle),
        }
    }

    /// Feeds one complete response message.
    ///
    /// Returns `Ok(None)` for NRC 0x78 (deadline extended to P2*). A message
    /// at or after the deadline is a timeout, not a late response. Any error
    /// ends the request; use the raw bytes in the error for diagnostics.
    pub fn on_message(
        &mut self,
        bytes: &[u8],
        now: Duration,
    ) -> Result<Option<Completed>, UdsError> {
        if matches!(self.phase, Phase::Idle) {
            return Err(UdsError::NoRequest);
        }
        self.advance(now)?;
        let Phase::Response { started, .. } = self.phase else {
            return self.fail(UdsError::UnexpectedConfirmation);
        };
        if bytes.len() > self.config.max_payload {
            return self.fail(UdsError::ResponseTooLong {
                len: bytes.len(),
                max: self.config.max_payload,
            });
        }
        let Some((request, _)) = &self.active else {
            return self.fail(UdsError::NoRequest);
        };
        let expected_sid = request.sid();
        let decoded = decode_response(request, bytes, &self.config.did_lengths);
        let response = match decoded {
            Ok(response) => response,
            Err(CodecError::WrongSid { .. }) => {
                return self.fail(UdsError::Mismatch {
                    expected_sid,
                    raw: bytes.to_vec(),
                });
            }
            Err(error) => {
                return self.fail(UdsError::Malformed {
                    error,
                    raw: bytes.to_vec(),
                });
            }
        };
        if let Response::Negative { sid, nrc } = &response {
            if *sid != expected_sid {
                return self.fail(UdsError::Mismatch {
                    expected_sid,
                    raw: bytes.to_vec(),
                });
            }
            if *nrc == Nrc::ResponsePending {
                if self.pending >= self.config.max_pending {
                    return self.fail(UdsError::PendingLimit);
                }
                self.pending += 1;
                self.phase = Phase::Response {
                    started,
                    deadline: now.saturating_add(self.config.p2_star),
                    transfer_started: false,
                };
                return Ok(None);
            }
        }
        let pending_count = self.pending;
        let (request, request_bytes) = self.finish().unwrap_or_default_pair();
        Ok(Some(Completed {
            request,
            request_bytes,
            response_bytes: bytes.to_vec(),
            response: Some(response),
            pending_count,
            elapsed: now.saturating_sub(started),
        }))
    }

    /// Notifies the client that the owner observed the beginning of a
    /// segmented response. `prefix` must contain at least three UDS bytes and
    /// identify the expected positive SID or a negative response for the
    /// expected request SID. A matching notification received before the
    /// current deadline replaces it with `now + transfer_timeout` once;
    /// repeated notifications never extend it. Returns whether it was
    /// accepted. The owner should call this only after confirming a segmented
    /// response start at its transport layer.
    pub fn on_response_start(
        &mut self,
        prefix: &[u8],
        now: Duration,
        transfer_timeout: Duration,
    ) -> Result<bool, UdsError> {
        if matches!(self.phase, Phase::Idle) {
            return Err(UdsError::NoRequest);
        }
        self.advance(now)?;
        let Phase::Response {
            started,
            transfer_started,
            ..
        } = self.phase
        else {
            return self.fail(UdsError::UnexpectedConfirmation);
        };
        if transfer_started || transfer_timeout.is_zero() || prefix.len() < 3 {
            return Ok(false);
        }
        let Some((request, _)) = &self.active else {
            return self.fail(UdsError::NoRequest);
        };
        let expected_sid = request.sid();
        if prefix[0] != expected_sid.wrapping_add(0x40)
            && !(prefix[0] == 0x7f && prefix[1] == expected_sid)
        {
            return Ok(false);
        }
        self.phase = Phase::Response {
            started,
            deadline: now.saturating_add(transfer_timeout),
            transfer_started: true,
        };
        Ok(true)
    }
}

/// Helper so internal invariants never panic.
trait OrDefaultPair {
    fn unwrap_or_default_pair(self) -> (Request, Vec<u8>);
}

impl OrDefaultPair for Option<(Request, Vec<u8>)> {
    fn unwrap_or_default_pair(self) -> (Request, Vec<u8>) {
        self.unwrap_or((
            Request::Raw {
                sid: 0,
                data: Vec::new(),
            },
            Vec::new(),
        ))
    }
}
