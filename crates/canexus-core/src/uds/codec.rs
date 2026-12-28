//! Typed UDS request and response codec.
//!
//! Decoding never panics: every malformed, truncated or oversized input maps
//! to a [`CodecError`]. Raw bytes are always kept by callers next to the
//! decoded form (REQ-DIAG-004).

use std::time::Duration;

/// Service identifiers handled by the typed codec.
pub mod sid {
    pub const SESSION_CONTROL: u8 = 0x10;
    pub const ECU_RESET: u8 = 0x11;
    pub const CLEAR_DTC: u8 = 0x14;
    pub const READ_DTC: u8 = 0x19;
    pub const READ_DID: u8 = 0x22;
    pub const WRITE_DID: u8 = 0x2e;
    pub const SECURITY_ACCESS: u8 = 0x27;
    pub const ROUTINE_CONTROL: u8 = 0x31;
    pub const TESTER_PRESENT: u8 = 0x3e;
    // Observed only; this codec does not build requests for the following.
    pub const READ_MEMORY: u8 = 0x23;
    pub const READ_SCALING: u8 = 0x24;
    pub const COMMUNICATION_CONTROL: u8 = 0x28;
    pub const AUTHENTICATION: u8 = 0x29;
    pub const READ_PERIODIC: u8 = 0x2a;
    pub const DEFINE_DID: u8 = 0x2c;
    pub const IO_CONTROL: u8 = 0x2f;
    pub const REQUEST_DOWNLOAD: u8 = 0x34;
    pub const REQUEST_UPLOAD: u8 = 0x35;
    pub const TRANSFER_DATA: u8 = 0x36;
    pub const TRANSFER_EXIT: u8 = 0x37;
    pub const FILE_TRANSFER: u8 = 0x38;
    pub const WRITE_MEMORY: u8 = 0x3d;
    pub const SECURED_DATA: u8 = 0x84;
    pub const DTC_SETTING: u8 = 0x85;
    pub const RESPONSE_ON_EVENT: u8 = 0x86;
    pub const LINK_CONTROL: u8 = 0x87;
    /// Negative response marker.
    pub const NEGATIVE: u8 = 0x7f;
    /// Offset added to a request SID in a positive response.
    pub const POSITIVE_OFFSET: u8 = 0x40;
}

/// Bit that suppresses a positive response in a sub-function byte.
pub const SUPPRESS_POSITIVE_RESPONSE: u8 = 0x80;

/// Negative response codes. Unlisted codes are preserved in `Unknown`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Nrc {
    GeneralReject,
    ServiceNotSupported,
    SubFunctionNotSupported,
    IncorrectMessageLengthOrInvalidFormat,
    ResponseTooLong,
    BusyRepeatRequest,
    ConditionsNotCorrect,
    RequestSequenceError,
    NoResponseFromSubnetComponent,
    FailurePreventsExecutionOfRequestedAction,
    RequestOutOfRange,
    SecurityAccessDenied,
    AuthenticationRequired,
    InvalidKey,
    ExceededNumberOfAttempts,
    RequiredTimeDelayNotExpired,
    UploadDownloadNotAccepted,
    TransferDataSuspended,
    GeneralProgrammingFailure,
    WrongBlockSequenceCounter,
    ResponsePending,
    SubFunctionNotSupportedInActiveSession,
    ServiceNotSupportedInActiveSession,
    RpmTooHigh,
    RpmTooLow,
    EngineIsRunning,
    EngineIsNotRunning,
    EngineRunTimeTooLow,
    TemperatureTooHigh,
    TemperatureTooLow,
    VehicleSpeedTooHigh,
    VehicleSpeedTooLow,
    ThrottlePedalTooHigh,
    ThrottlePedalTooLow,
    TransmissionRangeNotInNeutral,
    TransmissionRangeNotInGear,
    BrakeSwitchNotClosed,
    ShifterLeverNotInPark,
    TorqueConverterClutchLocked,
    VoltageTooHigh,
    VoltageTooLow,
    /// Code without a named variant; never holds a value that has one.
    Unknown(u8),
}

macro_rules! nrc_table {
    ($($variant:ident = $code:literal),+ $(,)?) => {
        impl Nrc {
            /// Decodes a wire code, preserving unlisted values.
            #[must_use]
            pub const fn from_code(code: u8) -> Self {
                match code {
                    $($code => Self::$variant,)+
                    other => Self::Unknown(other),
                }
            }

            /// Returns the wire code.
            #[must_use]
            pub const fn code(self) -> u8 {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Unknown(code) => code,
                }
            }
        }
    };
}

nrc_table! {
    GeneralReject = 0x10,
    ServiceNotSupported = 0x11,
    SubFunctionNotSupported = 0x12,
    IncorrectMessageLengthOrInvalidFormat = 0x13,
    ResponseTooLong = 0x14,
    BusyRepeatRequest = 0x21,
    ConditionsNotCorrect = 0x22,
    RequestSequenceError = 0x24,
    NoResponseFromSubnetComponent = 0x25,
    FailurePreventsExecutionOfRequestedAction = 0x26,
    RequestOutOfRange = 0x31,
    SecurityAccessDenied = 0x33,
    AuthenticationRequired = 0x34,
    InvalidKey = 0x35,
    ExceededNumberOfAttempts = 0x36,
    RequiredTimeDelayNotExpired = 0x37,
    UploadDownloadNotAccepted = 0x70,
    TransferDataSuspended = 0x71,
    GeneralProgrammingFailure = 0x72,
    WrongBlockSequenceCounter = 0x73,
    ResponsePending = 0x78,
    SubFunctionNotSupportedInActiveSession = 0x7e,
    ServiceNotSupportedInActiveSession = 0x7f,
    RpmTooHigh = 0x81,
    RpmTooLow = 0x82,
    EngineIsRunning = 0x83,
    EngineIsNotRunning = 0x84,
    EngineRunTimeTooLow = 0x85,
    TemperatureTooHigh = 0x86,
    TemperatureTooLow = 0x87,
    VehicleSpeedTooHigh = 0x88,
    VehicleSpeedTooLow = 0x89,
    ThrottlePedalTooHigh = 0x8a,
    ThrottlePedalTooLow = 0x8b,
    TransmissionRangeNotInNeutral = 0x8c,
    TransmissionRangeNotInGear = 0x8d,
    BrakeSwitchNotClosed = 0x8f,
    ShifterLeverNotInPark = 0x90,
    TorqueConverterClutchLocked = 0x91,
    VoltageTooHigh = 0x92,
    VoltageTooLow = 0x93,
}

/// Diagnostic session type (7-bit sub-function).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionType {
    Default,
    Programming,
    Extended,
    Other(u8),
}

impl SessionType {
    /// Decodes the low seven bits of a sub-function byte.
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code & 0x7f {
            1 => Self::Default,
            2 => Self::Programming,
            3 => Self::Extended,
            other => Self::Other(other),
        }
    }

    /// Returns the 7-bit sub-function value.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Default => 1,
            Self::Programming => 2,
            Self::Extended => 3,
            Self::Other(code) => code & 0x7f,
        }
    }
}

/// ECU reset type (7-bit sub-function).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResetType {
    Hard,
    KeyOffOn,
    Soft,
    Other(u8),
}

impl ResetType {
    /// Decodes the low seven bits of a sub-function byte.
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code & 0x7f {
            1 => Self::Hard,
            2 => Self::KeyOffOn,
            3 => Self::Soft,
            other => Self::Other(other),
        }
    }

    /// Returns the 7-bit sub-function value.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Hard => 1,
            Self::KeyOffOn => 2,
            Self::Soft => 3,
            Self::Other(code) => code & 0x7f,
        }
    }
}

/// RoutineControl sub-function (7-bit).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoutineControlType {
    Start,
    Stop,
    RequestResults,
    /// Other value; rejected by the encoder and the virtual server.
    Other(u8),
}

impl RoutineControlType {
    /// Decodes the low seven bits of a sub-function byte.
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code & 0x7f {
            1 => Self::Start,
            2 => Self::Stop,
            3 => Self::RequestResults,
            other => Self::Other(other),
        }
    }

    /// Returns the sub-function value.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Start => 1,
            Self::Stop => 2,
            Self::RequestResults => 3,
            Self::Other(code) => code & 0x7f,
        }
    }
}

/// Seed or key bytes. Debug output never shows the content, and the buffer is
/// overwritten with zeros on drop (best effort; the compiler or allocator may
/// still leave copies, for example after `Clone` or `expose().to_vec()`).
/// Each clone is wiped on its own drop. Equality is not constant time.
#[derive(Clone, Eq, PartialEq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    /// Wraps bytes.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Exposes the bytes; callers must not log them.
    #[must_use]
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// Number of bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.iter_mut().for_each(|b| *b = 0);
        std::hint::black_box(&mut self.0);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl From<Vec<u8>> for SecretBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBytes(<{} bytes redacted>)", self.0.len())
    }
}

/// Supported ReadDTCInformation sub-functions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadDtc {
    /// Sub-function 0x01.
    NumberByStatusMask { mask: u8 },
    /// Sub-function 0x02.
    ByStatusMask { mask: u8 },
    /// Sub-function 0x0A.
    SupportedDtcs,
}

impl ReadDtc {
    /// Sub-function byte without the suppress bit.
    #[must_use]
    pub const fn sub_function(self) -> u8 {
        match self {
            Self::NumberByStatusMask { .. } => 0x01,
            Self::ByStatusMask { .. } => 0x02,
            Self::SupportedDtcs => 0x0a,
        }
    }
}

/// Typed diagnostic request.
#[derive(Clone, Eq, PartialEq)]
pub enum Request {
    SessionControl {
        session: SessionType,
        suppress_positive_response: bool,
    },
    EcuReset {
        reset: ResetType,
        suppress_positive_response: bool,
    },
    TesterPresent {
        suppress_positive_response: bool,
    },
    /// One or more DIDs; the list must not be empty.
    ReadDataByIdentifier {
        dids: Vec<u16>,
    },
    WriteDataByIdentifier {
        did: u16,
        data: Vec<u8>,
    },
    ReadDtcInformation(ReadDtc),
    /// SecurityAccess requestSeed. `level` is odd (0x01..=0x7D); `data` is the
    /// optional securityAccessDataRecord.
    SecurityAccessRequestSeed {
        level: u8,
        data: Vec<u8>,
    },
    /// SecurityAccess sendKey. `level` is the even sub-function (requestSeed
    /// level + 1, 0x02..=0x7E); `key` must not be empty.
    SecurityAccessSendKey {
        level: u8,
        key: SecretBytes,
    },
    /// RoutineControl with routine identifier and routineControlOptionRecord.
    RoutineControl {
        control: RoutineControlType,
        routine_id: u16,
        option: Vec<u8>,
    },
    /// 24-bit group of DTC; 0xFFFFFF means all groups.
    ClearDiagnosticInformation {
        group: u32,
    },
    /// Unknown or unmodelled service. The SID must not be 0x7F.
    Raw {
        sid: u8,
        data: Vec<u8>,
    },
}

/// Encoding or decoding failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    /// Empty message.
    Empty,
    /// Message longer than the configured limit.
    TooLong { len: usize, max: usize },
    /// Sub-function does not fit seven bits or SID is reserved.
    InvalidField,
    /// Read request without DIDs.
    NoIdentifiers,
    /// Clear group does not fit 24 bits.
    InvalidGroup,
    /// Message shorter or longer than the service format permits.
    BadLength,
    /// Response SID does not equal request SID + 0x40.
    WrongSid { expected: u8, actual: u8 },
    /// Sub-function or DID echo differs from the request.
    EchoMismatch,
    /// Multi-DID response needs a length that the caller did not provide.
    UnknownDidLength(u16),
    /// Response data ends before the announced record.
    Truncated,
}

impl Request {
    /// Service identifier of the request.
    #[must_use]
    pub fn sid(&self) -> u8 {
        match self {
            Self::SessionControl { .. } => sid::SESSION_CONTROL,
            Self::EcuReset { .. } => sid::ECU_RESET,
            Self::TesterPresent { .. } => sid::TESTER_PRESENT,
            Self::ReadDataByIdentifier { .. } => sid::READ_DID,
            Self::WriteDataByIdentifier { .. } => sid::WRITE_DID,
            Self::ReadDtcInformation(_) => sid::READ_DTC,
            Self::SecurityAccessRequestSeed { .. } | Self::SecurityAccessSendKey { .. } => {
                sid::SECURITY_ACCESS
            }
            Self::RoutineControl { .. } => sid::ROUTINE_CONTROL,
            Self::ClearDiagnosticInformation { .. } => sid::CLEAR_DTC,
            Self::Raw { sid, .. } => *sid,
        }
    }

    /// True when the sub-function asks the server to omit a positive response.
    #[must_use]
    pub fn suppresses_positive_response(&self) -> bool {
        matches!(
            self,
            Self::SessionControl {
                suppress_positive_response: true,
                ..
            } | Self::EcuReset {
                suppress_positive_response: true,
                ..
            } | Self::TesterPresent {
                suppress_positive_response: true
            }
        )
    }

    /// Encodes the request, rejecting messages longer than `max_len`.
    pub fn encode(&self, max_len: usize) -> Result<Vec<u8>, CodecError> {
        let sub = |value: u8, suppress: bool| {
            value & 0x7f
                | if suppress {
                    SUPPRESS_POSITIVE_RESPONSE
                } else {
                    0
                }
        };
        let mut out = vec![self.sid()];
        match self {
            Self::SessionControl {
                session,
                suppress_positive_response,
            } => {
                if let SessionType::Other(code) = session {
                    if *code > 0x7f {
                        return Err(CodecError::InvalidField);
                    }
                }
                out.push(sub(session.code(), *suppress_positive_response));
            }
            Self::EcuReset {
                reset,
                suppress_positive_response,
            } => {
                if let ResetType::Other(code) = reset {
                    if *code > 0x7f {
                        return Err(CodecError::InvalidField);
                    }
                }
                out.push(sub(reset.code(), *suppress_positive_response));
            }
            Self::TesterPresent {
                suppress_positive_response,
            } => out.push(sub(0, *suppress_positive_response)),
            Self::ReadDataByIdentifier { dids } => {
                if dids.is_empty() {
                    return Err(CodecError::NoIdentifiers);
                }
                check_len(1 + dids.len().saturating_mul(2), max_len)?;
                for did in dids {
                    out.extend_from_slice(&did.to_be_bytes());
                }
            }
            Self::WriteDataByIdentifier { did, data } => {
                check_len(3usize.saturating_add(data.len()), max_len)?;
                out.extend_from_slice(&did.to_be_bytes());
                out.extend_from_slice(data);
            }
            Self::ReadDtcInformation(read) => {
                out.push(read.sub_function());
                match read {
                    ReadDtc::NumberByStatusMask { mask } | ReadDtc::ByStatusMask { mask } => {
                        out.push(*mask);
                    }
                    ReadDtc::SupportedDtcs => {}
                }
            }
            Self::SecurityAccessRequestSeed { level, data } => {
                if level.is_multiple_of(2) || *level > 0x7d {
                    return Err(CodecError::InvalidField);
                }
                check_len(2usize.saturating_add(data.len()), max_len)?;
                out.push(*level);
                out.extend_from_slice(data);
            }
            Self::SecurityAccessSendKey { level, key } => {
                if !level.is_multiple_of(2) || *level == 0 || *level > 0x7e || key.is_empty() {
                    return Err(CodecError::InvalidField);
                }
                check_len(2usize.saturating_add(key.len()), max_len)?;
                out.push(*level);
                out.extend_from_slice(key.expose());
            }
            Self::RoutineControl {
                control,
                routine_id,
                option,
            } => {
                if matches!(control, RoutineControlType::Other(_)) {
                    return Err(CodecError::InvalidField);
                }
                check_len(4usize.saturating_add(option.len()), max_len)?;
                out.push(control.code());
                out.extend_from_slice(&routine_id.to_be_bytes());
                out.extend_from_slice(option);
            }
            Self::ClearDiagnosticInformation { group } => {
                if *group > 0x00ff_ffff {
                    return Err(CodecError::InvalidGroup);
                }
                out.extend_from_slice(&group.to_be_bytes()[1..]);
            }
            Self::Raw { sid, data } => {
                if *sid == sid::NEGATIVE {
                    return Err(CodecError::InvalidField);
                }
                check_len(1usize.saturating_add(data.len()), max_len)?;
                out.extend_from_slice(data);
            }
        }
        check_len(out.len(), max_len)?;
        Ok(out)
    }
}

fn check_len(len: usize, max: usize) -> Result<(), CodecError> {
    if len > max {
        Err(CodecError::TooLong { len, max })
    } else {
        Ok(())
    }
}

/// One identifier and its data bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataRecord {
    pub did: u16,
    pub data: Vec<u8>,
}

/// DTC and its status byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DtcRecord {
    /// 24-bit DTC value.
    pub code: u32,
    pub status: u8,
}

/// Decoded ReadDTCInformation positive response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DtcReport {
    Count {
        status_availability_mask: u8,
        format_identifier: u8,
        count: u16,
    },
    List {
        status_availability_mask: u8,
        dtcs: Vec<DtcRecord>,
    },
}

/// Decoded response to a known request.
#[derive(Clone, Eq, PartialEq)]
pub enum Response {
    Negative {
        /// Request SID named by the negative response.
        sid: u8,
        nrc: Nrc,
    },
    SessionControl {
        session: SessionType,
        p2: Duration,
        p2_star: Duration,
    },
    EcuReset {
        reset: ResetType,
        power_down_time: Option<u8>,
    },
    TesterPresent,
    ReadDataByIdentifier {
        records: Vec<DataRecord>,
    },
    WriteDataByIdentifier {
        did: u16,
    },
    ReadDtcInformation(DtcReport),
    /// Positive response to requestSeed; an all-zero seed means that the
    /// level is already unlocked.
    SecurityAccessSeed {
        level: u8,
        seed: SecretBytes,
    },
    SecurityAccessKeyAccepted {
        level: u8,
    },
    RoutineControl {
        control: RoutineControlType,
        routine_id: u16,
        /// routineStatusRecord (may be empty).
        status: Vec<u8>,
    },
    ClearDiagnosticInformation,
    /// Positive response to a raw request: bytes after the response SID.
    Raw {
        sid: u8,
        data: Vec<u8>,
    },
}

impl Response {
    /// Returns the NRC for a negative response.
    #[must_use]
    pub fn nrc(&self) -> Option<Nrc> {
        match self {
            Self::Negative { nrc, .. } => Some(*nrc),
            _ => None,
        }
    }
}

/// Caller-provided DID lengths for splitting multi-DID responses.
pub type DidLengths = [(u16, usize)];

fn did_length(lengths: &DidLengths, did: u16) -> Option<usize> {
    lengths.iter().find(|(d, _)| *d == did).map(|(_, l)| *l)
}

/// Parses a negative response (`7F sid nrc`) without request context.
pub fn parse_negative(bytes: &[u8]) -> Option<Result<(u8, Nrc), CodecError>> {
    if bytes.first() != Some(&sid::NEGATIVE) {
        return None;
    }
    Some(match bytes {
        [_, sid, nrc] => Ok((*sid, Nrc::from_code(*nrc))),
        _ => Err(CodecError::BadLength),
    })
}

/// Decodes a response message for `request`.
///
/// A negative response is returned as [`Response::Negative`] regardless of
/// which SID it names; matching is the client's responsibility. Positive
/// responses must carry `request SID + 0x40` and the required echoes. For a
/// multi-DID read, `lengths` must contain every DID except possibly the last;
/// the last record takes the remaining bytes (and must match its known length
/// if one is supplied).
pub fn decode_response(
    request: &Request,
    bytes: &[u8],
    lengths: &DidLengths,
) -> Result<Response, CodecError> {
    let (&first, rest) = bytes.split_first().ok_or(CodecError::Empty)?;
    if let Some(negative) = parse_negative(bytes) {
        let (sid, nrc) = negative?;
        return Ok(Response::Negative { sid, nrc });
    }
    let expected = request.sid().wrapping_add(sid::POSITIVE_OFFSET);
    if first != expected {
        return Err(CodecError::WrongSid {
            expected,
            actual: first,
        });
    }
    match request {
        Request::SessionControl { session, .. } => {
            let [sub, p2_hi, p2_lo, ps_hi, ps_lo] = rest else {
                return Err(CodecError::BadLength);
            };
            if sub & 0x7f != session.code() {
                return Err(CodecError::EchoMismatch);
            }
            Ok(Response::SessionControl {
                session: SessionType::from_code(*sub),
                p2: Duration::from_millis(u64::from(u16::from_be_bytes([*p2_hi, *p2_lo]))),
                p2_star: Duration::from_millis(
                    10 * u64::from(u16::from_be_bytes([*ps_hi, *ps_lo])),
                ),
            })
        }
        Request::EcuReset { reset, .. } => {
            let (&sub, extra) = rest.split_first().ok_or(CodecError::BadLength)?;
            if sub & 0x7f != reset.code() {
                return Err(CodecError::EchoMismatch);
            }
            let power_down_time = match extra {
                [] => None,
                [time] => Some(*time),
                _ => return Err(CodecError::BadLength),
            };
            Ok(Response::EcuReset {
                reset: ResetType::from_code(sub),
                power_down_time,
            })
        }
        Request::TesterPresent { .. } => match rest {
            [0] => Ok(Response::TesterPresent),
            [_] => Err(CodecError::EchoMismatch),
            _ => Err(CodecError::BadLength),
        },
        Request::ReadDataByIdentifier { dids } => decode_read_did(dids, rest, lengths),
        Request::WriteDataByIdentifier { did, .. } => match rest {
            [hi, lo] if u16::from_be_bytes([*hi, *lo]) == *did => {
                Ok(Response::WriteDataByIdentifier { did: *did })
            }
            [_, _] => Err(CodecError::EchoMismatch),
            _ => Err(CodecError::BadLength),
        },
        Request::ReadDtcInformation(read) => decode_dtc(*read, rest),
        Request::SecurityAccessRequestSeed { level, .. } => {
            let (&sub, seed) = rest.split_first().ok_or(CodecError::BadLength)?;
            if sub != *level {
                return Err(CodecError::EchoMismatch);
            }
            if seed.is_empty() {
                return Err(CodecError::BadLength);
            }
            Ok(Response::SecurityAccessSeed {
                level: sub,
                seed: SecretBytes::new(seed.to_vec()),
            })
        }
        Request::SecurityAccessSendKey { level, .. } => match rest {
            [sub] if sub == level => Ok(Response::SecurityAccessKeyAccepted { level: *sub }),
            [_] => Err(CodecError::EchoMismatch),
            _ => Err(CodecError::BadLength),
        },
        Request::RoutineControl {
            control,
            routine_id,
            ..
        } => {
            let [sub, hi, lo, status @ ..] = rest else {
                return Err(CodecError::BadLength);
            };
            if *sub != control.code() || u16::from_be_bytes([*hi, *lo]) != *routine_id {
                return Err(CodecError::EchoMismatch);
            }
            Ok(Response::RoutineControl {
                control: *control,
                routine_id: *routine_id,
                status: status.to_vec(),
            })
        }
        Request::ClearDiagnosticInformation { .. } => {
            if rest.is_empty() {
                Ok(Response::ClearDiagnosticInformation)
            } else {
                Err(CodecError::BadLength)
            }
        }
        Request::Raw { sid, .. } => Ok(Response::Raw {
            sid: *sid,
            data: rest.to_vec(),
        }),
    }
}

fn decode_read_did(
    dids: &[u16],
    mut rest: &[u8],
    lengths: &DidLengths,
) -> Result<Response, CodecError> {
    let mut records = Vec::with_capacity(dids.len().min(64));
    for (index, did) in dids.iter().enumerate() {
        let (echo, tail) = rest.split_at_checked(2).ok_or(CodecError::Truncated)?;
        if u16::from_be_bytes([echo[0], echo[1]]) != *did {
            return Err(CodecError::EchoMismatch);
        }
        let last = index + 1 == dids.len();
        let known = did_length(lengths, *did);
        let length = match (known, last) {
            (Some(length), _) => length,
            (None, true) => tail.len(),
            (None, false) => return Err(CodecError::UnknownDidLength(*did)),
        };
        let (data, tail) = tail.split_at_checked(length).ok_or(CodecError::Truncated)?;
        if last && !tail.is_empty() {
            return Err(CodecError::BadLength);
        }
        records.push(DataRecord {
            did: *did,
            data: data.to_vec(),
        });
        rest = tail;
    }
    Ok(Response::ReadDataByIdentifier { records })
}

fn decode_dtc(read: ReadDtc, rest: &[u8]) -> Result<Response, CodecError> {
    let (&sub, body) = rest.split_first().ok_or(CodecError::BadLength)?;
    if sub & 0x7f != read.sub_function() {
        return Err(CodecError::EchoMismatch);
    }
    match read {
        ReadDtc::NumberByStatusMask { .. } => {
            let [mask, format, hi, lo] = body else {
                return Err(CodecError::BadLength);
            };
            Ok(Response::ReadDtcInformation(DtcReport::Count {
                status_availability_mask: *mask,
                format_identifier: *format,
                count: u16::from_be_bytes([*hi, *lo]),
            }))
        }
        ReadDtc::ByStatusMask { .. } | ReadDtc::SupportedDtcs => {
            let (&mask, records) = body.split_first().ok_or(CodecError::BadLength)?;
            let (chunks, remainder) = records.as_chunks::<4>();
            if !remainder.is_empty() {
                return Err(CodecError::BadLength);
            }
            let dtcs = chunks
                .iter()
                .map(|c| DtcRecord {
                    code: u32::from_be_bytes([0, c[0], c[1], c[2]]),
                    status: c[3],
                })
                .collect();
            Ok(Response::ReadDtcInformation(DtcReport::List {
                status_availability_mask: mask,
                dtcs,
            }))
        }
    }
}

/// Marker used instead of secret-bearing bytes in `Debug` output.
fn redacted(len: usize) -> String {
    format!("<{len} bytes redacted>")
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionControl {
                session,
                suppress_positive_response,
            } => f
                .debug_struct("SessionControl")
                .field("session", session)
                .field("suppress_positive_response", suppress_positive_response)
                .finish(),
            Self::EcuReset {
                reset,
                suppress_positive_response,
            } => f
                .debug_struct("EcuReset")
                .field("reset", reset)
                .field("suppress_positive_response", suppress_positive_response)
                .finish(),
            Self::TesterPresent {
                suppress_positive_response,
            } => f
                .debug_struct("TesterPresent")
                .field("suppress_positive_response", suppress_positive_response)
                .finish(),
            Self::ReadDataByIdentifier { dids } => f
                .debug_struct("ReadDataByIdentifier")
                .field("dids", dids)
                .finish(),
            Self::WriteDataByIdentifier { did, data } => f
                .debug_struct("WriteDataByIdentifier")
                .field("did", did)
                .field("data", data)
                .finish(),
            Self::ReadDtcInformation(read) => {
                f.debug_tuple("ReadDtcInformation").field(read).finish()
            }
            Self::SecurityAccessRequestSeed { level, data } => f
                .debug_struct("SecurityAccessRequestSeed")
                .field("level", level)
                .field("data", &format_args!("{}", redacted(data.len())))
                .finish(),
            Self::SecurityAccessSendKey { level, key } => f
                .debug_struct("SecurityAccessSendKey")
                .field("level", level)
                .field("key", key)
                .finish(),
            Self::RoutineControl {
                control,
                routine_id,
                option,
            } => f
                .debug_struct("RoutineControl")
                .field("control", control)
                .field("routine_id", routine_id)
                .field("option", option)
                .finish(),
            Self::ClearDiagnosticInformation { group } => f
                .debug_struct("ClearDiagnosticInformation")
                .field("group", group)
                .finish(),
            Self::Raw { sid, data } => {
                let mut d = f.debug_struct("Raw");
                d.field("sid", sid);
                if *sid == sid::SECURITY_ACCESS {
                    d.field("data", &format_args!("{}", redacted(data.len())));
                } else {
                    d.field("data", data);
                }
                d.finish()
            }
        }
    }
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Negative { sid, nrc } => f
                .debug_struct("Negative")
                .field("sid", sid)
                .field("nrc", nrc)
                .finish(),
            Self::SessionControl {
                session,
                p2,
                p2_star,
            } => f
                .debug_struct("SessionControl")
                .field("session", session)
                .field("p2", p2)
                .field("p2_star", p2_star)
                .finish(),
            Self::EcuReset {
                reset,
                power_down_time,
            } => f
                .debug_struct("EcuReset")
                .field("reset", reset)
                .field("power_down_time", power_down_time)
                .finish(),
            Self::TesterPresent => f.write_str("TesterPresent"),
            Self::ReadDataByIdentifier { records } => f
                .debug_struct("ReadDataByIdentifier")
                .field("records", records)
                .finish(),
            Self::WriteDataByIdentifier { did } => f
                .debug_struct("WriteDataByIdentifier")
                .field("did", did)
                .finish(),
            Self::ReadDtcInformation(report) => {
                f.debug_tuple("ReadDtcInformation").field(report).finish()
            }
            Self::SecurityAccessSeed { level, seed } => f
                .debug_struct("SecurityAccessSeed")
                .field("level", level)
                .field("seed", seed)
                .finish(),
            Self::SecurityAccessKeyAccepted { level } => f
                .debug_struct("SecurityAccessKeyAccepted")
                .field("level", level)
                .finish(),
            Self::RoutineControl {
                control,
                routine_id,
                status,
            } => f
                .debug_struct("RoutineControl")
                .field("control", control)
                .field("routine_id", routine_id)
                .field("status", status)
                .finish(),
            Self::ClearDiagnosticInformation => f.write_str("ClearDiagnosticInformation"),
            Self::Raw { sid, data } => {
                let mut d = f.debug_struct("Raw");
                d.field("sid", sid);
                // Positive 0x27 responses carry seeds.
                if *sid == sid::SECURITY_ACCESS {
                    d.field("data", &format_args!("{}", redacted(data.len())));
                } else {
                    d.field("data", data);
                }
                d.finish()
            }
        }
    }
}
