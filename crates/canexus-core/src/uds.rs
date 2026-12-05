//! Transport-independent, bounded UDS request/response primitives.
//!
//! The owner supplies authorized, route- and generation-scoped transport,
//! monotonic timestamps and actual request transmission confirmations.

use std::time::Duration;

/// A supported typed service or raw diagnostic request construction error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    Empty,
    InvalidServiceId(u8),
    InvalidSession,
    EmptyRecord,
    InvalidDtcGroup,
    Capacity { required: usize, available: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Expectation<'a> {
    Raw(&'a [u8]),
    Session(u8),
    TesterPresent,
    ReadDid(u16),
    WriteDid(u16),
    DtcCount,
    DtcList,
    ClearDtc,
}

/// Immutable application PDU and positive-response validation contract.
///
/// Raw requests deliberately do not infer service-specific echo fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request<'a> {
    bytes: &'a [u8],
    expectation: Expectation<'a>,
}

impl<'a> Request<'a> {
    /// Borrows an arbitrary request with an explicit positive-response echo.
    ///
    /// The SID must admit a distinct positive SID (SID + 0x40), excluding
    /// the negative-response marker 0x7f. This does not validate OEM services
    /// or authorize requests. Only requests expecting a response are supported.
    pub fn raw(bytes: &'a [u8], positive_echo: &'a [u8]) -> Result<Self, RequestError> {
        let sid = *bytes.first().ok_or(RequestError::Empty)?;
        if !matches!(sid, 1..=0x3e | 0x80..=0xbe) {
            return Err(RequestError::InvalidServiceId(sid));
        }
        Ok(Self {
            bytes,
            expectation: Expectation::Raw(positive_echo),
        })
    }

    /// Exact application-layer request bytes.
    #[must_use]
    pub const fn bytes(self) -> &'a [u8] {
        self.bytes
    }

    /// Request service identifier.
    #[must_use]
    pub fn sid(self) -> u8 {
        self.bytes[0]
    }

    /// Expected positive response service identifier.
    #[must_use]
    pub fn positive_sid(self) -> u8 {
        self.sid() + 0x40
    }
}

/// Initial typed physical-addressing service profile.
///
/// No suppress-positive-response bit, multiple-DID read, OEM DTC memory
/// selection, security access or flashing behavior is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Service<'a> {
    DiagnosticSession(u8),
    TesterPresent,
    ReadDid(u16),
    WriteDid { did: u16, record: &'a [u8] },
    ReadDtcCount { status_mask: u8 },
    ReadDtcList { status_mask: u8 },
    ClearDtc { group: u32 },
}

impl Service<'_> {
    /// Encodes into caller-owned storage and binds the expected response.
    ///
    /// All validation and capacity checks occur before modifying the buffer.
    pub fn encode(self, output: &mut [u8]) -> Result<Request<'_>, RequestError> {
        let mut header = [0; 4];
        let (header_len, record, expectation): (usize, &[u8], Expectation<'_>) = match self {
            Self::DiagnosticSession(session) => {
                if !(1..=0x7f).contains(&session) {
                    return Err(RequestError::InvalidSession);
                }
                header[..2].copy_from_slice(&[0x10, session]);
                (2, &[][..], Expectation::Session(session))
            }
            Self::TesterPresent => {
                header[..2].copy_from_slice(&[0x3e, 0]);
                (2, &[][..], Expectation::TesterPresent)
            }
            Self::ReadDid(did) => {
                let [hi, lo] = did.to_be_bytes();
                header[..3].copy_from_slice(&[0x22, hi, lo]);
                (3, &[][..], Expectation::ReadDid(did))
            }
            Self::WriteDid { did, record } => {
                if record.is_empty() {
                    return Err(RequestError::EmptyRecord);
                }
                let [hi, lo] = did.to_be_bytes();
                header[..3].copy_from_slice(&[0x2e, hi, lo]);
                (3, record, Expectation::WriteDid(did))
            }
            Self::ReadDtcCount { status_mask } => {
                header[..3].copy_from_slice(&[0x19, 1, status_mask]);
                (3, &[][..], Expectation::DtcCount)
            }
            Self::ReadDtcList { status_mask } => {
                header[..3].copy_from_slice(&[0x19, 2, status_mask]);
                (3, &[][..], Expectation::DtcList)
            }
            Self::ClearDtc { group } => {
                if group > 0x00ff_ffff {
                    return Err(RequestError::InvalidDtcGroup);
                }
                let [_, a, b, c] = group.to_be_bytes();
                header.copy_from_slice(&[0x14, a, b, c]);
                (4, &[][..], Expectation::ClearDtc)
            }
        };
        let required = header_len.saturating_add(record.len());
        if output.len() < required {
            return Err(RequestError::Capacity {
                required,
                available: output.len(),
            });
        }
        output[..header_len].copy_from_slice(&header[..header_len]);
        output[header_len..required].copy_from_slice(record);
        Ok(Request {
            bytes: &output[..required],
            expectation,
        })
    }
}

/// Negative response code; unknown/OEM codes are preserved verbatim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nrc(pub u8);

impl Nrc {
    pub const RESPONSE_PENDING: Self = Self(0x78);

    /// Standard names for a selected subset; unknown codes remain numeric.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        match self.0 {
            0x10 => Some("generalReject"),
            0x11 => Some("serviceNotSupported"),
            0x12 => Some("subFunctionNotSupported"),
            0x13 => Some("incorrectMessageLengthOrInvalidFormat"),
            0x14 => Some("responseTooLong"),
            0x21 => Some("busyRepeatRequest"),
            0x22 => Some("conditionsNotCorrect"),
            0x24 => Some("requestSequenceError"),
            0x31 => Some("requestOutOfRange"),
            0x33 => Some("securityAccessDenied"),
            0x35 => Some("invalidKey"),
            0x36 => Some("exceedNumberOfAttempts"),
            0x37 => Some("requiredTimeDelayNotExpired"),
            0x72 => Some("generalProgrammingFailure"),
            0x78 => Some("requestCorrectlyReceivedResponsePending"),
            0x7e => Some("subFunctionNotSupportedInActiveSession"),
            0x7f => Some("serviceNotSupportedInActiveSession"),
            _ => None,
        }
    }
}

/// Server timing values advertised by DiagnosticSessionControl.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionTiming {
    pub p2: Duration,
    pub p2_star: Duration,
}

/// One three-byte DTC and its status byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DtcRecord {
    pub code: u32,
    pub status: u8,
}

/// Validated borrowed DTC list from ReadDTCInformation subfunction 0x02.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DtcList<'a> {
    pub status_availability_mask: u8,
    records: &'a [u8],
}

impl DtcList<'_> {
    /// Iterates over exact four-byte records without allocating.
    pub fn records(&self) -> impl ExactSizeIterator<Item = DtcRecord> + '_ {
        self.records
            .as_chunks::<4>()
            .0
            .iter()
            .map(|record| DtcRecord {
                code: u32::from_be_bytes([0, record[0], record[1], record[2]]),
                status: record[3],
            })
    }
}

/// Typed positive response contents, excluding the service identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Positive<'a> {
    Raw(&'a [u8]),
    Session {
        session: u8,
        timing: SessionTiming,
    },
    TesterPresent,
    ReadDid {
        did: u16,
        record: &'a [u8],
    },
    WriteDid(u16),
    DtcCount {
        status_availability_mask: u8,
        format: u8,
        count: u16,
    },
    DtcList(DtcList<'a>),
    ClearDtc,
}

/// Final response preserving the original application PDU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Response<'a> {
    Positive { raw: &'a [u8], detail: Positive<'a> },
    Negative { raw: &'a [u8], sid: u8, nrc: Nrc },
}

/// Invalid or mismatched response on the selected diagnostic route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseError {
    Malformed,
    EchoMismatch,
}

fn positive<'a>(
    expectation: Expectation<'_>,
    bytes: &'a [u8],
) -> Result<Positive<'a>, ResponseError> {
    let mismatch = ResponseError::EchoMismatch;
    let malformed = ResponseError::Malformed;
    match expectation {
        Expectation::Raw(echo) => {
            if !bytes.starts_with(echo) {
                return Err(mismatch);
            }
            Ok(Positive::Raw(bytes))
        }
        Expectation::Session(expected) => {
            let [session, p2_hi, p2_lo, star_hi, star_lo] = bytes else {
                return Err(malformed);
            };
            if *session != expected {
                return Err(mismatch);
            }
            Ok(Positive::Session {
                session: *session,
                timing: SessionTiming {
                    p2: Duration::from_millis(u64::from(u16::from_be_bytes([*p2_hi, *p2_lo]))),
                    p2_star: Duration::from_millis(
                        u64::from(u16::from_be_bytes([*star_hi, *star_lo])) * 10,
                    ),
                },
            })
        }
        Expectation::TesterPresent => {
            if bytes.len() != 1 {
                return Err(malformed);
            }
            if bytes[0] != 0 {
                return Err(mismatch);
            }
            Ok(Positive::TesterPresent)
        }
        Expectation::ReadDid(expected) | Expectation::WriteDid(expected) => {
            let [hi, lo, record @ ..] = bytes else {
                return Err(malformed);
            };
            let did = u16::from_be_bytes([*hi, *lo]);
            if did != expected {
                return Err(mismatch);
            }
            match expectation {
                Expectation::ReadDid(_) if !record.is_empty() => {
                    Ok(Positive::ReadDid { did, record })
                }
                Expectation::WriteDid(_) if record.is_empty() => Ok(Positive::WriteDid(did)),
                _ => Err(malformed),
            }
        }
        Expectation::DtcCount => {
            let [sub, mask, format, hi, lo] = bytes else {
                return Err(malformed);
            };
            if *sub != 1 {
                return Err(mismatch);
            }
            Ok(Positive::DtcCount {
                status_availability_mask: *mask,
                format: *format,
                count: u16::from_be_bytes([*hi, *lo]),
            })
        }
        Expectation::DtcList => {
            let [sub, mask, records @ ..] = bytes else {
                return Err(malformed);
            };
            if *sub != 2 {
                return Err(mismatch);
            }
            if !records.len().is_multiple_of(4) {
                return Err(malformed);
            }
            Ok(Positive::DtcList(DtcList {
                status_availability_mask: *mask,
                records,
            }))
        }
        Expectation::ClearDtc if bytes.is_empty() => Ok(Positive::ClearDtc),
        Expectation::ClearDtc => Err(malformed),
    }
}

/// Timing and memory limits for one diagnostic transaction.
///
/// P2 and P2* cover response start; a separate bound covers reassembly.
/// Overall timeout begins at construction and also bounds repeated pending.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub send_timeout: Duration,
    pub p2: Duration,
    pub p2_star: Duration,
    pub response_transfer_timeout: Duration,
    pub overall_timeout: Duration,
    pub max_pending: u32,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
}

/// Terminal transaction failures and rejected transition attempts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimits,
    RequestTooLarge,
    ResponseTooLarge,
    SendTimeout,
    P2Timeout,
    P2StarTimeout,
    ResponseTransferTimeout,
    OverallTimeout,
    PendingLimit,
    ClockRegressed,
    InvalidResponse(ResponseError),
    UnexpectedResponseStart,
    NoPendingRequest,
    TransportFailure,
    CaptureGap,
    Cancelled,
}

/// Terminal completion includes positive or final negative responses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Ready,
    WaitingSendConfirmation,
    WaitingP2,
    WaitingP2Star,
    Receiving,
    Complete,
    Failed(Error),
}

/// At most one proposal for a request; never an implicit retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Poll<'a> {
    Request(&'a [u8]),
    Pending,
    Complete,
}

/// Result of observing a complete response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<'a> {
    Ignored,
    Pending { count: u32 },
    Complete(Response<'a>),
}

#[derive(Clone, Copy)]
enum Phase {
    Ready,
    Sending(Duration),
    Waiting { since: Duration, extended: bool },
    Receiving(Duration),
    Complete,
    Failed(Error),
}

/// Single-request state machine, independent of CAN/ISO-TP or DoIP.
///
/// The caller must enforce authorization, one outstanding request per
/// physical ECU route, source/channel/generation identity and transport
/// ordering. A late same-SID/same-echo response cannot be distinguished on
/// the wire; the owner must isolate stale transactions before reuse.
/// This object never transmits, retries, sleeps or allocates.
pub struct Transaction<'a> {
    request: Request<'a>,
    limits: Limits,
    phase: Phase,
    created: Duration,
    last_time: Duration,
    pending: u32,
}

impl<'a> Transaction<'a> {
    pub fn new(request: Request<'a>, limits: Limits, now: Duration) -> Result<Self, Error> {
        if limits.send_timeout.is_zero()
            || limits.p2.is_zero()
            || limits.p2_star.is_zero()
            || limits.response_transfer_timeout.is_zero()
            || limits.overall_timeout.is_zero()
            || limits.max_request_bytes == 0
            || limits.max_response_bytes == 0
        {
            return Err(Error::InvalidLimits);
        }
        if request.bytes().len() > limits.max_request_bytes {
            return Err(Error::RequestTooLarge);
        }
        Ok(Self {
            request,
            limits,
            phase: Phase::Ready,
            created: now,
            last_time: now,
            pending: 0,
        })
    }

    #[must_use]
    pub fn status(&self) -> Status {
        match self.phase {
            Phase::Ready => Status::Ready,
            Phase::Sending(_) => Status::WaitingSendConfirmation,
            Phase::Waiting {
                extended: false, ..
            } => Status::WaitingP2,
            Phase::Waiting { extended: true, .. } => Status::WaitingP2Star,
            Phase::Receiving(_) => Status::Receiving,
            Phase::Complete => Status::Complete,
            Phase::Failed(error) => Status::Failed(error),
        }
    }

    #[must_use]
    pub const fn pending_count(&self) -> u32 {
        self.pending
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.phase = Phase::Failed(error);
        Err(error)
    }

    fn abort(&mut self, error: Error) {
        if !matches!(self.phase, Phase::Complete | Phase::Failed(_)) {
            self.phase = Phase::Failed(error);
        }
    }

    /// Stops future proposals. The owner cancels queued transport work.
    pub fn cancel(&mut self) {
        self.abort(Error::Cancelled);
    }

    /// Reports a terminal transport failure for this request.
    pub fn transport_failed(&mut self) {
        self.abort(Error::TransportFailure);
    }

    /// Invalidates an unfinished request on a capture gap or route change.
    pub fn abort_gap(&mut self) {
        self.abort(Error::CaptureGap);
    }

    /// Checks inclusive deadlines without requiring incoming traffic.
    pub fn tick(&mut self, now: Duration) -> Result<(), Error> {
        match self.phase {
            Phase::Complete => return Ok(()),
            Phase::Failed(error) => return Err(error),
            _ => {}
        }
        if now < self.last_time {
            return self.fail(Error::ClockRegressed);
        }
        self.last_time = now;
        if now - self.created >= self.limits.overall_timeout {
            return self.fail(Error::OverallTimeout);
        }
        match self.phase {
            Phase::Sending(since) if now - since >= self.limits.send_timeout => {
                self.fail(Error::SendTimeout)
            }
            Phase::Waiting {
                since,
                extended: false,
            } if now - since >= self.limits.p2 => self.fail(Error::P2Timeout),
            Phase::Waiting {
                since,
                extended: true,
            } if now - since >= self.limits.p2_star => self.fail(Error::P2StarTimeout),
            Phase::Receiving(since) if now - since >= self.limits.response_transfer_timeout => {
                self.fail(Error::ResponseTransferTimeout)
            }
            _ => Ok(()),
        }
    }

    /// Proposes the immutable request once, without starting P2.
    pub fn poll(&mut self, now: Duration) -> Result<Poll<'a>, Error> {
        self.tick(now)?;
        match self.phase {
            Phase::Ready => {
                self.phase = Phase::Sending(now);
                Ok(Poll::Request(self.request.bytes()))
            }
            Phase::Complete => Ok(Poll::Complete),
            _ => Ok(Poll::Pending),
        }
    }

    /// Confirms the complete request PDU was transmitted successfully.
    ///
    /// Confirmation is scoped to this single transaction, not to one CAN
    /// frame or enqueue time. Duplicate confirmations do not advance state.
    pub fn confirm_sent(&mut self, now: Duration) -> Result<(), Error> {
        self.tick(now)?;
        if !matches!(self.phase, Phase::Sending(_)) {
            return Err(Error::NoPendingRequest);
        }
        self.phase = Phase::Waiting {
            since: now,
            extended: false,
        };
        Ok(())
    }

    fn waiting(&self) -> bool {
        matches!(self.phase, Phase::Waiting { .. } | Phase::Receiving(_))
    }

    fn matches_response(&self, bytes: &[u8]) -> Result<bool, ResponseError> {
        match bytes {
            [] | [0x7f] => Err(ResponseError::Malformed),
            [0x7f, sid, ..] => Ok(*sid == self.request.sid()),
            [sid, ..] => Ok(*sid == self.request.positive_sid()),
        }
    }

    /// Reports a matching first transport fragment before full reassembly.
    ///
    /// Supply at least the positive SID, or negative marker and request SID.
    /// The owner validates route and transfer identity; foreign service IDs
    /// cannot extend the P2 deadline. A second matching start aborts.
    /// Single-frame responses may directly use on_response.
    pub fn response_started(&mut self, prefix: &[u8], now: Duration) -> Result<bool, Error> {
        self.tick(now)?;
        if !self.waiting() {
            return Ok(false);
        }
        match self.matches_response(prefix) {
            Ok(false) => return Ok(false),
            Err(error) => return self.fail(Error::InvalidResponse(error)),
            Ok(true) => {}
        }
        if prefix.len() > self.limits.max_response_bytes {
            return self.fail(Error::ResponseTooLarge);
        }
        if matches!(self.phase, Phase::Receiving(_)) {
            return self.fail(Error::UnexpectedResponseStart);
        }
        self.phase = Phase::Receiving(now);
        Ok(true)
    }

    /// Observes a complete application PDU, retaining its exact raw bytes.
    ///
    /// NRC 0x78 restarts P2* within the configured pending and overall
    /// bounds. All other valid NRCs are terminal negative results, including
    /// unknown OEM values; no automatic retry is attempted.
    pub fn on_response<'r>(&mut self, bytes: &'r [u8], now: Duration) -> Result<Event<'r>, Error> {
        self.tick(now)?;
        if !self.waiting() {
            return Ok(Event::Ignored);
        }
        match self.matches_response(bytes) {
            Ok(false) if matches!(self.phase, Phase::Receiving(_)) => {
                return self.fail(Error::InvalidResponse(ResponseError::EchoMismatch));
            }
            Ok(false) => return Ok(Event::Ignored),
            Err(error) => return self.fail(Error::InvalidResponse(error)),
            Ok(true) => {}
        }
        if bytes.len() > self.limits.max_response_bytes {
            return self.fail(Error::ResponseTooLarge);
        }
        if bytes[0] == 0x7f {
            let [_, sid, code] = bytes else {
                return self.fail(Error::InvalidResponse(ResponseError::Malformed));
            };
            if *code == 0 {
                return self.fail(Error::InvalidResponse(ResponseError::Malformed));
            }
            let nrc = Nrc(*code);
            if nrc == Nrc::RESPONSE_PENDING {
                if self.pending >= self.limits.max_pending {
                    return self.fail(Error::PendingLimit);
                }
                self.pending += 1;
                self.phase = Phase::Waiting {
                    since: now,
                    extended: true,
                };
                return Ok(Event::Pending {
                    count: self.pending,
                });
            }
            self.phase = Phase::Complete;
            return Ok(Event::Complete(Response::Negative {
                raw: bytes,
                sid: *sid,
                nrc,
            }));
        }
        let detail = match positive(self.request.expectation, &bytes[1..]) {
            Ok(detail) => detail,
            Err(error) => return self.fail(Error::InvalidResponse(error)),
        };
        self.phase = Phase::Complete;
        Ok(Event::Complete(Response::Positive { raw: bytes, detail }))
    }
}
