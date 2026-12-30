//! Toolkit-independent UDS diagnostics controller (DEV-039).
//!
//! The controller owns a UDS [`Client`] and a [`VirtualServer`] and connects
//! them through the real ISO-TP sender and receiver state machines in a
//! virtual loop with explicit, monotonic virtual time (REQ-SIM-003). Nothing
//! sleeps, blocks or touches a clock: one request is a pure computation whose
//! work is bounded by the ISO-TP payload limit, so it is safe to call from the
//! UI thread. Form input and raw hex input both produce the same
//! [`Request`] model (REQ-DIAG-007, REQ-DIAG-009); every request is gated by
//! an explicit [`Authorization`] (REQ-DIAG-006) and recorded with raw bytes,
//! decoded result and transport frames (REQ-DIAG-004).

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Duration;

use canexus_core::can::{CanFrameFlags, CanId};
use canexus_core::event::EventDirection;
use canexus_core::uds::{
    Authorization, Client, ClientConfig, DataRecord, DidAccess, DidEntry, DtcRecord, DtcReport,
    Nrc, ReadDtc, Request, ResetType, Response, ServerConfig, SessionType, Tick, UdsError,
    VirtualServer, DEFAULT_MAX_PAYLOAD,
};
use canexus_plugin_isotp::{
    receive::{RxConfig, RxError},
    transmit::{Padding, TxConfig, TxError, TxLink},
    virtual_link::{Error as VirtualError, Event as VirtualEvent, FrameKind, Link},
    Addressing, SeparationTime,
};
use canexus_plugin_uds::{
    session::{unknown_did_length, Failure, Report},
    Route,
};

/// Maximum number of retained history entries.
pub const HISTORY_LIMIT: usize = 256;
/// Maximum number of transport frames retained per entry.
pub const FRAMES_PER_ENTRY_LIMIT: usize = 256;
/// Maximum raw/hex input length in bytes.
pub const INPUT_BYTES_LIMIT: usize = 4095;
/// Maximum DIDs in one form request (fits the 4095-byte message limit).
pub const MAX_FORM_DIDS: usize = 2047;
/// Maximum characters accepted by the DID text field.
pub const DID_TEXT_LIMIT: usize = 12_000;
/// Upper bound of ISO-TP loop iterations for one message transfer.
const TRANSFER_STEP_LIMIT: usize = 10_000;
/// Virtual bus time consumed by each CAN frame.
const FRAME_TIME: Duration = Duration::from_millis(1);
/// Virtual gap between a request message and each server message.
const SERVER_LATENCY: Duration = Duration::from_millis(10);

/// CAN identifiers of the diagnostic link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkAddressing {
    /// Tester to ECU request identifier.
    pub request_id: u16,
    /// ECU to tester response identifier.
    pub response_id: u16,
}

impl Default for LinkAddressing {
    fn default() -> Self {
        Self {
            request_id: 0x7e0,
            response_id: 0x7e8,
        }
    }
}

/// Direction of a transport frame relative to the tester.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Sent by the tester.
    Tx,
    /// Received by the tester.
    Rx,
}

/// One ISO-TP CAN frame observed on the virtual link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransportFrame {
    /// Direction relative to the tester.
    pub direction: Direction,
    /// Virtual time of the frame.
    pub at: Duration,
    /// Raw CAN identifier.
    pub id: u32,
    /// Payload bytes.
    pub data: Vec<u8>,
}

/// Result classification of a history entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Positive response with a decoded summary.
    Positive(String),
    /// Positive response suppressed by the request.
    Suppressed,
    /// Negative response.
    Negative {
        /// NRC wire code.
        code: u8,
        /// Human-readable NRC name.
        name: String,
    },
    /// Refused locally by the authorization gate; nothing was sent.
    Blocked(String),
    /// Transport, timeout or protocol failure.
    Failed(String),
}

/// One recorded request with its result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryEntry {
    /// Monotonic entry number.
    pub number: u64,
    /// Bus and identifiers of a request on the measurement bus; `None` for
    /// the built-in demo ECU.
    pub link: Option<String>,
    /// Service display name.
    pub service: &'static str,
    /// Service identifier of the request.
    pub sid: u8,
    /// Encoded request bytes (empty if encoding failed).
    pub request_bytes: Vec<u8>,
    /// Final response bytes (empty if none).
    pub response_bytes: Vec<u8>,
    /// Decoded result.
    pub outcome: Outcome,
    /// DTCs of a positive DTC list.
    pub dtcs: Vec<DtcRecord>,
    /// Time from the request to the first response frame, on the bus only.
    pub first_reply: Option<Duration>,
    /// Time from confirmed TX to completion.
    pub elapsed: Duration,
    /// P2 limit applied.
    pub p2: Duration,
    /// P2* limit applied after pending responses.
    pub p2_star: Duration,
    /// Number of NRC 0x78 messages seen.
    pub pending_count: u8,
    /// Retained transport frames, bounded by [`FRAMES_PER_ENTRY_LIMIT`].
    pub frames: Vec<TransportFrame>,
    /// Frames omitted because of the bound.
    pub frames_dropped: usize,
}

impl HistoryEntry {
    /// The timing limit that governed the final response.
    #[must_use]
    pub fn p2_used(&self) -> Duration {
        if self.pending_count > 0 {
            self.p2_star
        } else {
            self.p2
        }
    }
}

/// Failure of the user input before any request exists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputError(pub String);

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn input_error<T>(message: impl Into<String>) -> Result<T, InputError> {
    Err(InputError(message.into()))
}

/// Parses hexadecimal bytes separated by whitespace or commas.
///
/// Each token may carry a `0x` prefix and must have an even number of digits.
/// Never panics on arbitrary text.
pub fn parse_hex_bytes(text: &str) -> Result<Vec<u8>, InputError> {
    let mut bytes = Vec::new();
    for token in text.split(|c: char| c.is_whitespace() || c == ',') {
        if token.is_empty() {
            continue;
        }
        let digits = token
            .strip_prefix("0x")
            .or_else(|| token.strip_prefix("0X"))
            .unwrap_or(token);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return input_error(format!("\"{token}\" is not hexadecimal"));
        }
        if digits.len() % 2 != 0 {
            return input_error(format!(
                "\"{token}\" has an odd number of digits; write whole bytes"
            ));
        }
        for pair in digits.as_bytes().chunks(2) {
            // Both bytes were verified as ASCII hex digits above.
            let value = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("00"), 16)
                .map_err(|_| InputError("invalid hexadecimal digit".into()))?;
            bytes.push(value);
            if bytes.len() > INPUT_BYTES_LIMIT {
                return input_error(format!("input exceeds {INPUT_BYTES_LIMIT} bytes"));
            }
        }
    }
    Ok(bytes)
}

fn parse_hex_number(text: &str, max_digits: usize, what: &str) -> Result<u32, InputError> {
    let trimmed = text.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if digits.is_empty() {
        return input_error(format!("{what} is empty"));
    }
    if digits.len() > max_digits || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return input_error(format!(
            "{what} must be 1 to {max_digits} hexadecimal digits"
        ));
    }
    u32::from_str_radix(digits, 16).map_err(|_| InputError(format!("{what} is not hexadecimal")))
}

/// Converts raw request bytes into the shared request model.
///
/// Known services with exactly matching layouts become typed requests, so a
/// raw `22 F1 90` equals the form request for DID 0xF190. Everything else is
/// kept as [`Request::Raw`], which needs the separate raw authorization.
pub fn request_from_bytes(bytes: &[u8]) -> Result<Request, InputError> {
    let Some((&sid, rest)) = bytes.split_first() else {
        return input_error("raw request is empty");
    };
    if sid == 0x7f {
        return input_error("0x7F is a negative-response marker, not a request service");
    }
    let sub = rest.first().copied().unwrap_or(0);
    let suppress = sub & 0x80 != 0;
    let typed = match (sid, rest.len()) {
        (0x10, 1) => Some(Request::SessionControl {
            session: SessionType::from_code(sub),
            suppress_positive_response: suppress,
        }),
        (0x11, 1) => Some(Request::EcuReset {
            reset: ResetType::from_code(sub),
            suppress_positive_response: suppress,
        }),
        (0x3e, 1) if sub & 0x7f == 0 => Some(Request::TesterPresent {
            suppress_positive_response: suppress,
        }),
        (0x22, n) if n >= 2 && n % 2 == 0 => Some(Request::ReadDataByIdentifier {
            dids: rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair))
                .collect(),
        }),
        (0x2e, n) if n >= 3 => Some(Request::WriteDataByIdentifier {
            did: u16::from_be_bytes([rest[0], rest[1]]),
            data: rest[2..].to_vec(),
        }),
        (0x19, 2) if sub == 0x01 => {
            Some(Request::ReadDtcInformation(ReadDtc::NumberByStatusMask {
                mask: rest[1],
            }))
        }
        (0x19, 2) if sub == 0x02 => Some(Request::ReadDtcInformation(ReadDtc::ByStatusMask {
            mask: rest[1],
        })),
        (0x19, 1) if sub == 0x0a => Some(Request::ReadDtcInformation(ReadDtc::SupportedDtcs)),
        (0x14, 3) => Some(Request::ClearDiagnosticInformation {
            group: u32::from_be_bytes([0, rest[0], rest[1], rest[2]]),
        }),
        _ => None,
    };
    Ok(typed.unwrap_or_else(|| Request::Raw {
        sid,
        data: rest.to_vec(),
    }))
}

/// Service display name.
#[must_use]
pub fn service_name(request: &Request) -> &'static str {
    match request {
        Request::SessionControl { .. } => "DiagnosticSessionControl",
        Request::EcuReset { .. } => "ECUReset",
        Request::TesterPresent { .. } => "TesterPresent",
        Request::ReadDataByIdentifier { .. } => "ReadDataByIdentifier",
        Request::WriteDataByIdentifier { .. } => "WriteDataByIdentifier",
        Request::ReadDtcInformation(_) => "ReadDTCInformation",
        Request::ClearDiagnosticInformation { .. } => "ClearDiagnosticInformation",
        Request::SecurityAccessRequestSeed { .. } | Request::SecurityAccessSendKey { .. } => {
            "SecurityAccess"
        }
        Request::RoutineControl { .. } => "RoutineControl",
        Request::Raw { .. } => "Raw service",
    }
}

/// Splits a CamelCase variant name into words, e.g. `RequestOutOfRange`.
#[must_use]
pub fn nrc_name(nrc: Nrc) -> String {
    let debug = format!("{nrc:?}");
    let name = debug.split('(').next().unwrap_or("");
    if name == "Unknown" {
        return "Unknown NRC".into();
    }
    let mut out = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && index > 0 {
            out.push(' ');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Formats bytes as upper-case spaced hex.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02X}");
    }
    out
}

fn describe_response(response: &Response) -> String {
    match response {
        Response::Negative { nrc, .. } => {
            format!("NRC 0x{:02X} {}", nrc.code(), nrc_name(*nrc))
        }
        Response::SessionControl {
            session,
            p2,
            p2_star,
        } => format!(
            "Session {session:?}, P2 {} ms, P2* {} ms",
            p2.as_millis(),
            p2_star.as_millis()
        ),
        Response::EcuReset { reset, .. } => format!("Reset {reset:?} accepted"),
        Response::TesterPresent => "TesterPresent acknowledged".into(),
        Response::ReadDataByIdentifier { records } => records
            .iter()
            .map(|DataRecord { did, data }| {
                let text: String = data
                    .iter()
                    .map(|&b| {
                        if (0x20..0x7f).contains(&b) {
                            b as char
                        } else {
                            '.'
                        }
                    })
                    .collect();
                format!("DID 0x{did:04X} = {} \"{text}\"", hex(data))
            })
            .collect::<Vec<_>>()
            .join("; "),
        Response::WriteDataByIdentifier { did } => format!("DID 0x{did:04X} written"),
        Response::ReadDtcInformation(DtcReport::Count { count, .. }) => {
            format!("{count} DTC(s)")
        }
        Response::ReadDtcInformation(DtcReport::List { dtcs, .. }) => {
            if dtcs.is_empty() {
                "No DTCs".into()
            } else {
                dtcs.iter()
                    .map(|d| {
                        let label = dtc_label(d.code);
                        format!("{:06X} {label} (status 0x{:02X})", d.code, d.status)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        Response::ClearDiagnosticInformation => "DTCs cleared".into(),
        // Seed bytes are security material and are never displayed.
        Response::SecurityAccessSeed { level, .. } => {
            format!("Seed received for level 0x{level:02X}")
        }
        Response::SecurityAccessKeyAccepted { level } => {
            format!("Security level 0x{level:02X} unlocked")
        }
        Response::RoutineControl {
            control,
            routine_id,
            status,
        } => format!(
            "Routine 0x{routine_id:04X} {control:?}, status {}",
            hex(status)
        ),
        Response::Raw { sid, data } => {
            format!("Response SID 0x{:02X}, data {}", sid, hex(data))
        }
    }
}

pub(crate) fn describe_error(error: &UdsError) -> String {
    match error {
        UdsError::P2Timeout => "No response within P2".into(),
        UdsError::P2StarTimeout => "No response within P2* after responsePending".into(),
        UdsError::PendingLimit => "Too many responsePending (0x78) messages".into(),
        UdsError::Encode(error) => format!("Request cannot be encoded: {error:?}"),
        UdsError::Mismatch { raw, .. } => {
            format!("Response does not match the request: {}", hex(raw))
        }
        UdsError::Malformed { error, raw } => {
            format!("Malformed response ({error:?}): {}", hex(raw))
        }
        other => format!("{other:?}"),
    }
}

fn blocked_message(request: &Request) -> String {
    match request {
        Request::Raw { sid, .. } => format!(
            "Unmodelled raw service 0x{sid:02X} needs \"Allow unmodelled raw services\". Nothing was sent."
        ),
        other => format!(
            "{} (SID 0x{:02X}) is state-changing. Enable \"Allow state-changing requests\" to send it. Nothing was sent.",
            service_name(other),
            other.sid()
        ),
    }
}

/// Human-readable name of a diagnostic session for status display.
#[must_use]
pub fn session_label(session: SessionType) -> String {
    match session {
        SessionType::Default => "Default".into(),
        SessionType::Programming => "Programming".into(),
        SessionType::Extended => "Extended".into(),
        SessionType::Other(code) => format!("0x{code:02X}"),
    }
}

/// Service choices of the form UI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Service {
    SessionControl,
    EcuReset,
    TesterPresent,
    ReadDid,
    WriteDid,
    ReadDtc,
    ClearDtc,
}

impl Service {
    /// All services in display order.
    pub const ALL: [Service; 7] = [
        Service::SessionControl,
        Service::EcuReset,
        Service::TesterPresent,
        Service::ReadDid,
        Service::WriteDid,
        Service::ReadDtc,
        Service::ClearDtc,
    ];

    /// Display label including the SID.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Service::SessionControl => "0x10 DiagnosticSessionControl",
            Service::EcuReset => "0x11 ECUReset",
            Service::TesterPresent => "0x3E TesterPresent",
            Service::ReadDid => "0x22 ReadDataByIdentifier",
            Service::WriteDid => "0x2E WriteDataByIdentifier",
            Service::ReadDtc => "0x19 ReadDTCInformation",
            Service::ClearDtc => "0x14 ClearDiagnosticInformation",
        }
    }
}

/// ReadDTCInformation sub-function choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DtcSub {
    /// 0x01.
    Count,
    /// 0x02.
    ByMask,
    /// 0x0A.
    Supported,
}

/// Editable form state; [`FormState::build`] yields the shared request model.
#[derive(Clone, Debug)]
pub struct FormState {
    /// Selected service.
    pub service: Service,
    /// Target session for 0x10.
    pub session: SessionType,
    /// Reset type for 0x11.
    pub reset: ResetType,
    /// Set the suppressPosRspMsgIndicationBit.
    pub suppress: bool,
    /// Hex DID list for reads (0x22).
    pub did: String,
    /// Independent write target so a catalog read cannot retarget pending data.
    pub write_did: String,
    /// Hex data bytes for 0x2E.
    pub data: String,
    /// 0x19 sub-function.
    pub dtc_sub: DtcSub,
    /// Hex status mask for 0x19.
    pub mask: String,
    /// Hex 24-bit group for 0x14.
    pub group: String,
}

impl Default for FormState {
    fn default() -> Self {
        Self {
            service: Service::ReadDid,
            session: SessionType::Extended,
            reset: ResetType::Soft,
            suppress: false,
            did: "F190".into(),
            write_did: String::new(),
            data: String::new(),
            dtc_sub: DtcSub::ByMask,
            mask: "08".into(),
            group: "FFFFFF".into(),
        }
    }
}

impl FormState {
    /// Builds the request, reporting the first invalid field.
    pub fn build(&self) -> Result<Request, InputError> {
        Ok(match self.service {
            Service::SessionControl => Request::SessionControl {
                session: self.session,
                suppress_positive_response: self.suppress,
            },
            Service::EcuReset => Request::EcuReset {
                reset: self.reset,
                suppress_positive_response: self.suppress,
            },
            Service::TesterPresent => Request::TesterPresent {
                suppress_positive_response: self.suppress,
            },
            Service::ReadDid => {
                let mut dids = Vec::new();
                for token in self.did.split(|c: char| c.is_whitespace() || c == ',') {
                    if !token.is_empty() {
                        if dids.len() >= MAX_FORM_DIDS {
                            return input_error(format!("at most {MAX_FORM_DIDS} DIDs"));
                        }
                        dids.push(parse_hex_number(token, 4, "DID")? as u16);
                    }
                }
                if dids.is_empty() {
                    return input_error("DID is empty");
                }
                Request::ReadDataByIdentifier { dids }
            }
            Service::WriteDid => {
                let did = parse_hex_number(&self.write_did, 4, "DID")? as u16;
                let data = parse_hex_bytes(&self.data)?;
                if data.is_empty() {
                    return input_error("write data is empty");
                }
                Request::WriteDataByIdentifier { did, data }
            }
            Service::ReadDtc => {
                let mask = || parse_hex_number(&self.mask, 2, "status mask").map(|m| m as u8);
                Request::ReadDtcInformation(match self.dtc_sub {
                    DtcSub::Count => ReadDtc::NumberByStatusMask { mask: mask()? },
                    DtcSub::ByMask => ReadDtc::ByStatusMask { mask: mask()? },
                    DtcSub::Supported => ReadDtc::SupportedDtcs,
                })
            }
            Service::ClearDtc => Request::ClearDiagnosticInformation {
                group: parse_hex_number(&self.group, 6, "DTC group")?,
            },
        })
    }
}

fn demo_server_config() -> ServerConfig {
    ServerConfig {
        dids: vec![
            DidEntry {
                did: 0xf190,
                data: b"WCNX0DEMO00000001".to_vec(),
                access: DidAccess::ReadOnly,
            },
            DidEntry {
                did: 0xf195,
                data: b"SW 1.4.2".to_vec(),
                access: DidAccess::ReadOnly,
            },
            DidEntry {
                did: 0x0100,
                data: vec![0x01, 0x02, 0x03],
                access: DidAccess::Writable {
                    extended_only: true,
                },
            },
        ],
        dtcs: vec![
            DtcRecord {
                code: 0x012345,
                status: 0x09,
            },
            DtcRecord {
                code: 0x030000,
                status: 0x08,
            },
            DtcRecord {
                code: 0xc10028,
                status: 0x2f,
            },
        ],
        p2: Duration::from_millis(100),
        p2_star: Duration::from_millis(2000),
        // Writes answer once with responsePending to exercise P2*.
        pending: vec![(0x2e, 1)],
        ..ServerConfig::default()
    }
}

/// The demo ECU as a node of the virtual measurement bus (CAN 1, 7E0/7E8).
pub(crate) fn virtual_bus_ecu() -> Option<canexus_plugin_uds::sim::SimulatedEcu> {
    canexus_plugin_uds::sim::SimulatedEcu::new(
        Route::conventional(crate::virtual_xcp::CHANNEL, 0)?,
        VirtualServer::new(demo_server_config()),
    )
}

fn client_config(server: &ServerConfig) -> ClientConfig {
    ClientConfig {
        p2: server.p2,
        p2_star: server.p2_star,
        confirmation_timeout: Duration::from_millis(50),
        max_pending: 4,
        did_lengths: server.dids.iter().map(|d| (d.did, d.data.len())).collect(),
        ..ClientConfig::default()
    }
}

/// Description of a configured DID of the virtual ECU.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DidInfo {
    /// Identifier.
    pub did: u16,
    /// Current data.
    pub data: Vec<u8>,
    /// Write policy.
    pub access: DidAccess,
}

/// Request classes the user allowed for one target. Off by default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Access {
    /// Sessions other than default, reset, write, clear.
    pub state_changing: bool,
    /// Services without a typed form.
    pub raw: bool,
}

impl Access {
    /// The matching client authorization.
    #[must_use]
    pub fn authorization(self) -> Authorization {
        let mut auth = Authorization::read_only();
        if self.state_changing {
            auth = auth.with_state_changing();
        }
        if self.raw {
            auth = auth.with_raw();
        }
        auth
    }

    /// Why `request` would be refused, or `None` if it may be sent.
    #[must_use]
    pub fn blocked_reason(self, request: &Request) -> Option<String> {
        (!self.authorization().permits(request)).then(|| blocked_message(request))
    }
}

/// Channel and identifiers of a route, for example `CAN 1 · 7E0 → 7E8`.
#[must_use]
pub fn link_label(route: Route) -> String {
    let id = |id: CanId| {
        if id.is_extended() {
            format!("{:08X}", id.raw())
        } else {
            format!("{:03X}", id.raw())
        }
    };
    if route.is_functional() {
        let (channel, id) = (route.channel.get() + 1, id(route.request));
        return format!("CAN {channel} · {id} → all ECUs");
    }
    format!(
        "CAN {} · {} → {}",
        route.channel.get() + 1,
        id(route.request),
        id(route.response)
    )
}

fn outcome_of(response: &Response) -> Outcome {
    match response {
        Response::Negative { nrc, .. } => Outcome::Negative {
            code: nrc.code(),
            name: nrc_name(*nrc),
        },
        response => Outcome::Positive(describe_response(response)),
    }
}

fn dtc_list(response: &Response) -> Vec<DtcRecord> {
    match response {
        Response::ReadDtcInformation(DtcReport::List { dtcs, .. }) => dtcs.clone(),
        _ => Vec::new(),
    }
}

/// A DTC in the notation of ISO 15031-6, for example `P0123-45`.
#[must_use]
pub fn dtc_label(code: u32) -> String {
    let system = ['P', 'C', 'B', 'U'][(code >> 22 & 3) as usize];
    format!("{system}{:04X}-{:02X}", code >> 8 & 0x3fff, code & 0xff)
}

/// The set bits of a DTC status byte in words.
#[must_use]
pub fn dtc_status_text(status: u8) -> String {
    const BITS: [&str; 8] = [
        "failed now",
        "failed this cycle",
        "pending",
        "confirmed",
        "not tested since clear",
        "failed since clear",
        "not tested this cycle",
        "warning lamp",
    ];
    let set: Vec<&str> = BITS
        .iter()
        .enumerate()
        .filter(|(bit, _)| status & (1 << bit) != 0)
        .map(|(_, text)| *text)
        .collect();
    if set.is_empty() {
        "no bit set".into()
    } else {
        set.join(", ")
    }
}

/// Refusal of a functional request with several frames.
pub(crate) const NOT_SINGLE_FRAME: &str =
    "A request to all ECUs has to fit one frame: up to 7 bytes, or 62 with CAN FD";

fn describe_failure(failure: &Failure, response: &[u8]) -> Outcome {
    if let Some(did) = unknown_did_length(failure) {
        return Outcome::Positive(format!(
            "The length of DID 0x{did:04X} is not known, so the values cannot be separated. \
             Read it on its own once, then repeat this request."
        ));
    }
    if let (Failure::EarlyResponse(_), [0x7f, _, nrc]) = (failure, response) {
        let nrc = Nrc::from_code(*nrc);
        return Outcome::Negative {
            code: nrc.code(),
            name: nrc_name(nrc),
        };
    }
    Outcome::Failed(failure_text(failure))
}

/// Why a request has no usable answer, as one sentence.
pub(crate) fn failure_text(failure: &Failure) -> String {
    match failure {
        Failure::Uds(UdsError::P2Timeout) => "The ECU did not answer in time".into(),
        Failure::Uds(error) => describe_error(error),
        Failure::NotSingleFrame => NOT_SINGLE_FRAME.into(),
        Failure::NotOnBus => "The request was not seen on the bus. Check wiring, termination, \
                              bit rate and whether the ECU is on."
            .into(),
        Failure::OtherSender => {
            "Another sender used the request ID at the same time, so the answer is not certain"
                .into()
        }
        Failure::Request(TxError::FlowTimeout) => {
            "The ECU did not accept the long request (no flow control)".into()
        }
        Failure::Request(TxError::FlowFormatChanged)
        | Failure::Response(RxError::FormatMismatch) => {
            "The ECU answers in the other CAN format; change CAN FD".into()
        }
        Failure::Request(error) => format!("Sending the request failed: {error:?}"),
        Failure::Response(RxError::ConsecutiveTimeout) => {
            "The response stopped before its end".into()
        }
        Failure::Response(error) => format!("The response is damaged: {error:?}"),
        Failure::EarlyResponse(_) => "The ECU answered before the request was complete".into(),
        Failure::Overflow => "Too many frames arrived at once".into(),
        Failure::Send(reason) => format!("The adapter did not send the request: {reason}"),
        Failure::Cancelled(reason) => reason.clone(),
    }
}

/// The diagnostics controller: UDS client, virtual ECU and history.
pub struct Diagnostics {
    addressing: LinkAddressing,
    server_config: ServerConfig,
    client: Client,
    server: VirtualServer,
    now: Duration,
    history: VecDeque<HistoryEntry>,
    next_number: u64,
    access: Access,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl Diagnostics {
    /// Creates a controller with the seeded demo ECU.
    #[must_use]
    pub fn new() -> Self {
        let server_config = demo_server_config();
        let client = Client::new(client_config(&server_config), Duration::ZERO)
            .expect("demo client configuration is valid");
        Self {
            addressing: LinkAddressing::default(),
            client,
            server: VirtualServer::new(server_config.clone()),
            server_config,
            now: Duration::ZERO,
            history: VecDeque::new(),
            next_number: 1,
            access: Access::default(),
        }
    }

    /// Restores the demo ECU to its seeded state; keeps the history.
    pub fn reset_ecu(&mut self) {
        self.server = VirtualServer::new(self.server_config.clone());
        if let Ok(client) = Client::new(client_config(&self.server_config), self.now) {
            self.client = client;
        }
    }

    /// Link identifiers.
    #[must_use]
    pub fn addressing(&self) -> LinkAddressing {
        self.addressing
    }

    /// Whether state-changing requests are authorized.
    #[must_use]
    pub fn allow_state_changing(&self) -> bool {
        self.access.state_changing
    }

    /// Sets the state-changing authorization (off by default).
    pub fn set_allow_state_changing(&mut self, allow: bool) {
        self.access.state_changing = allow;
    }

    /// Whether unmodelled raw services are authorized.
    #[must_use]
    pub fn allow_raw(&self) -> bool {
        self.access.raw
    }

    /// Sets the raw-service authorization (off by default).
    pub fn set_allow_raw(&mut self, allow: bool) {
        self.access.raw = allow;
    }

    /// Current ECU session.
    #[must_use]
    pub fn ecu_session(&self) -> SessionType {
        self.server.session()
    }

    /// Explains why `request` would be blocked by the current authorization,
    /// or `None` when it may be sent. Uses the same check as [`Self::submit`],
    /// so the editor can warn before anything is attempted.
    #[must_use]
    pub fn blocked_reason(&self, request: &Request) -> Option<String> {
        self.access.blocked_reason(request)
    }

    /// Configured DIDs with their current data.
    #[must_use]
    pub fn dids(&self) -> Vec<DidInfo> {
        self.server_config
            .dids
            .iter()
            .map(|entry| DidInfo {
                did: entry.did,
                data: self
                    .server
                    .did_data(entry.did)
                    .unwrap_or(&entry.data)
                    .to_vec(),
                access: entry.access,
            })
            .collect()
    }

    /// DTCs currently stored in the virtual ECU.
    #[must_use]
    pub fn dtcs(&self) -> &[DtcRecord] {
        self.server.dtcs()
    }

    /// History, oldest first.
    #[must_use]
    pub fn history(&self) -> &VecDeque<HistoryEntry> {
        &self.history
    }

    /// Clears the history.
    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    /// Sends the form request.
    #[cfg(test)]
    pub fn submit_form(&mut self, form: &FormState) -> Result<u64, InputError> {
        let request = form.build()?;
        Ok(self.submit(request))
    }

    /// Parses `text` as hex bytes and sends it as a raw request.
    #[cfg(test)]
    pub fn submit_raw(&mut self, text: &str) -> Result<u64, InputError> {
        let request = request_from_bytes(&parse_hex_bytes(text)?)?;
        Ok(self.submit(request))
    }

    /// Runs one request through the virtual ISO-TP loop and records it.
    /// Returns the entry number. Work is bounded and never blocks.
    pub fn submit(&mut self, request: Request) -> u64 {
        let number = self.next_number;
        self.next_number += 1;
        let config = self.client.config().clone();
        let mut entry = HistoryEntry {
            number,
            link: None,
            service: service_name(&request),
            sid: request.sid(),
            request_bytes: request.encode(config.max_payload).unwrap_or_default(),
            response_bytes: Vec::new(),
            outcome: Outcome::Failed("not run".into()),
            dtcs: Vec::new(),
            first_reply: None,
            elapsed: Duration::ZERO,
            p2: config.p2,
            p2_star: config.p2_star,
            pending_count: 0,
            frames: Vec::new(),
            frames_dropped: 0,
        };
        self.now += Duration::from_millis(5);
        let outcome = self.exchange(request, &mut entry);
        entry.outcome = outcome;
        self.push(entry);
        number
    }

    fn push(&mut self, entry: HistoryEntry) {
        if self.history.len() >= HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }

    /// Records a request to the measurement bus without any frames.
    pub fn record_unsent(&mut self, request: &Request, route: Route, outcome: Outcome) -> u64 {
        let number = self.next_number;
        self.next_number += 1;
        self.push(HistoryEntry {
            number,
            link: Some(link_label(route)),
            service: service_name(request),
            sid: request.sid(),
            request_bytes: request.encode(DEFAULT_MAX_PAYLOAD).unwrap_or_default(),
            response_bytes: Vec::new(),
            outcome,
            dtcs: Vec::new(),
            first_reply: None,
            elapsed: Duration::ZERO,
            p2: Duration::ZERO,
            p2_star: Duration::ZERO,
            pending_count: 0,
            frames: Vec::new(),
            frames_dropped: 0,
        });
        number
    }

    /// Records a finished request of the measurement bus.
    pub fn record_report(&mut self, report: &Report) -> u64 {
        let outcome = match &report.result {
            Ok(None) => Outcome::Suppressed,
            Ok(Some(response)) => outcome_of(response),
            Err(Failure::Uds(UdsError::P2Timeout)) if report.route.is_functional() => {
                Outcome::Failed("No ECU answered in time".into())
            }
            Err(failure) => describe_failure(failure, &report.response_bytes),
        };
        let number = self.record_unsent(&report.request, report.route, outcome);
        if let Some(entry) = self.history.back_mut() {
            entry.response_bytes.clone_from(&report.response_bytes);
            if let Ok(Some(response)) = &report.result {
                entry.dtcs = dtc_list(response);
            }
            entry.first_reply = report.first_response;
            entry.elapsed = report.elapsed.unwrap_or_default();
            entry.pending_count = report.pending;
            entry.frames = report
                .frames
                .iter()
                .map(|frame| TransportFrame {
                    direction: match frame.direction {
                        EventDirection::Tx => Direction::Tx,
                        EventDirection::Rx => Direction::Rx,
                    },
                    at: frame.at.unwrap_or_default(),
                    id: frame.frame.id().raw(),
                    data: frame.frame.data().to_vec(),
                })
                .collect();
            entry.frames_dropped = report.omitted;
        }
        number
    }

    fn exchange(&mut self, request: Request, entry: &mut HistoryEntry) -> Outcome {
        let auth = self.access.authorization();
        let proposal = match self.client.begin(&auth, request.clone(), self.now) {
            Ok(proposal) => proposal,
            Err(UdsError::NotAuthorized { .. }) => {
                return Outcome::Blocked(blocked_message(&request));
            }
            Err(error) => return Outcome::Failed(describe_error(&error)),
        };
        match self.run_loop(&proposal.bytes, entry) {
            Ok(Some(done)) => {
                entry.request_bytes = done.request_bytes.clone();
                entry.response_bytes = done.response_bytes.clone();
                entry.elapsed = done.elapsed;
                entry.pending_count = done.pending_count;
                match &done.response {
                    None => Outcome::Suppressed,
                    Some(response) => {
                        entry.dtcs = dtc_list(response);
                        outcome_of(response)
                    }
                }
            }
            Ok(None) => Outcome::Failed("exchange ended without a result".into()),
            Err(message) => {
                self.client.cancel();
                Outcome::Failed(message)
            }
        }
    }

    fn run_loop(
        &mut self,
        request: &[u8],
        entry: &mut HistoryEntry,
    ) -> Result<Option<canexus_core::uds::Completed>, String> {
        let a = self.addressing;
        let (received, end) = transfer(
            a.request_id,
            a.response_id,
            request,
            self.now,
            true,
            entry,
            None,
        )?;
        self.now = end;
        self.client
            .confirm_sent(self.now)
            .map_err(|e| describe_error(&e))?;
        let replies = self.server.handle(&received);
        for reply in replies {
            self.now += SERVER_LATENCY;
            let client = &mut self.client;
            let now = &mut self.now;
            let (message, end) = transfer(
                a.response_id,
                a.request_id,
                &reply,
                *now,
                false,
                entry,
                Some(&mut |prefix, at| {
                    *now = (*now).max(at);
                    client
                        .on_response_start(
                            prefix,
                            at,
                            FRAME_TIME.saturating_mul(TRANSFER_STEP_LIMIT as u32),
                        )
                        .map(|_| ())
                        .map_err(|error| describe_error(&error))
                }),
            )?;
            self.now = end;
            match self.client.on_message(&message, self.now) {
                Ok(Some(done)) => return Ok(Some(done)),
                Ok(None) => {}
                Err(UdsError::Mismatch { .. } | UdsError::Malformed { .. }) => {
                    entry.response_bytes = message;
                    return Err("Response does not match the request".into());
                }
                Err(error) => return Err(describe_error(&error)),
            }
        }
        // No (further) message: advance virtual time to the deadline.
        if let canexus_core::uds::Status::WaitingResponse { deadline, .. } = self.client.status() {
            self.now = self.now.max(deadline);
        }
        match self.client.tick(self.now) {
            Ok(Tick::Done(done)) => Ok(Some(done)),
            Ok(_) => Err("no response".into()),
            Err(error) => Err(describe_error(&error)),
        }
    }
}

fn link(id: u16) -> Result<TxLink, String> {
    let id = CanId::standard(id).ok_or("CAN identifier out of range")?;
    TxLink::new(
        id,
        Addressing::Normal,
        CanFrameFlags::CLASSIC,
        8,
        Padding::Eight(0xcc),
    )
    .map_err(|e| format!("ISO-TP link: {e:?}"))
}

fn record(
    entry: &mut HistoryEntry,
    direction: Direction,
    at: Duration,
    frame: &canexus_core::can::CanFrame,
) {
    if entry.frames.len() < FRAMES_PER_ENTRY_LIMIT {
        entry.frames.push(TransportFrame {
            direction,
            at,
            id: frame.id().raw(),
            data: frame.data().to_vec(),
        });
    } else {
        entry.frames_dropped += 1;
    }
}

type ResponseStart<'a> = dyn FnMut(&[u8], Duration) -> Result<(), String> + 'a;

/// Moves one message through the registered virtual ISO-TP transport.
/// Returns the complete message and end time; UDS consumes only message bytes.
fn transfer(
    from: u16,
    to: u16,
    message: &[u8],
    now: Duration,
    tester_sends: bool,
    entry: &mut HistoryEntry,
    mut on_response_start: Option<&mut ResponseStart<'_>>,
) -> Result<(Vec<u8>, Duration), String> {
    let ms = Duration::from_millis;
    let to_id = CanId::standard(to).ok_or("CAN identifier out of range")?;
    let from_id = CanId::standard(from).ok_or("CAN identifier out of range")?;
    let (data_dir, flow_dir) = if tester_sends {
        (Direction::Tx, Direction::Rx)
    } else {
        (Direction::Rx, Direction::Tx)
    };
    let transport = Link {
        tx: TxConfig {
            link: link(from)?,
            flow_id: to_id,
            flow_addressing: Addressing::Normal,
            max_payload: INPUT_BYTES_LIMIT,
            flow_timeout: ms(100),
            confirmation_timeout: ms(50),
            max_wait_frames: 2,
        },
        rx: RxConfig {
            data_id: from_id,
            data_addressing: Addressing::Normal,
            flow_link: link(to)?,
            block_size: 4,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: ms(100),
            consecutive_timeout: ms(100),
        },
        receive_capacity: INPUT_BYTES_LIMIT,
        step: FRAME_TIME,
        max_steps: TRANSFER_STEP_LIMIT as u32,
    };
    transport
        .transfer(message, now, |event| {
            match event {
                VirtualEvent::Frame { kind, frame, at } => {
                    let direction = match kind {
                        FrameKind::Data => data_dir,
                        FrameKind::FlowControl => flow_dir,
                    };
                    record(entry, direction, at, frame);
                }
                VirtualEvent::FirstFrame { data, at } if !tester_sends => {
                    if let Some(callback) = on_response_start.as_deref_mut() {
                        callback(data, at)?;
                    }
                }
                VirtualEvent::FirstFrame { .. } => {}
            }
            Ok(())
        })
        .map_err(|error| match error {
            VirtualError::Observer(error) => error,
            other => format!("ISO-TP virtual transport: {other:?}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_in_the_other_can_format_names_the_switch() {
        for failure in [
            Failure::Request(TxError::FlowFormatChanged),
            Failure::Response(RxError::FormatMismatch),
        ] {
            let Outcome::Failed(text) = describe_failure(&failure, &[]) else {
                panic!("{failure:?}");
            };
            assert!(text.contains("CAN FD"), "{text}");
        }
    }

    fn read_form(did: &str) -> FormState {
        FormState {
            service: Service::ReadDid,
            did: did.into(),
            ..FormState::default()
        }
    }

    #[test]
    fn form_and_raw_read_share_request_and_response_bytes() {
        let mut diag = Diagnostics::new();
        diag.submit_form(&read_form("F190")).unwrap();
        diag.submit_raw("22 F1 90").unwrap();
        let (a, b) = (&diag.history()[0], &diag.history()[1]);
        assert_eq!(a.request_bytes, [0x22, 0xf1, 0x90]);
        assert_eq!(a.request_bytes, b.request_bytes);
        assert_eq!(a.response_bytes, b.response_bytes);
        assert_eq!(a.outcome, b.outcome);
        assert_eq!(a.response_bytes[..3], [0x62, 0xf1, 0x90]);
        assert!(matches!(a.outcome, Outcome::Positive(_)));
    }

    #[test]
    fn multi_frame_response_records_flow_control_frames() {
        let mut diag = Diagnostics::new();
        diag.submit_form(&read_form("F190")).unwrap();
        let entry = &diag.history()[0];
        assert_eq!(entry.response_bytes.len(), 20);
        // Request: single frame TX. Response: FF + CFs RX, FC TX.
        assert_eq!(entry.frames[0].direction, Direction::Tx);
        assert_eq!(entry.frames[0].id, 0x7e0);
        assert!(entry
            .frames
            .iter()
            .any(|f| f.direction == Direction::Rx && f.id == 0x7e8 && f.data[0] >> 4 == 1));
        assert!(entry
            .frames
            .iter()
            .any(|f| f.direction == Direction::Tx && f.data[0] >> 4 == 3));
        assert!(entry.elapsed > Duration::ZERO);
        assert_eq!(entry.p2_used(), entry.p2);
    }

    #[test]
    fn segmented_response_start_moves_deadline_past_p2() {
        let mut diag = Diagnostics::new();
        let mut config = client_config(&diag.server_config);
        // Request transfer + server latency + first frame start is 11 ms.
        config.p2 = Duration::from_millis(12);
        diag.client = Client::new(config, diag.now).unwrap();

        diag.submit_form(&read_form("F190")).unwrap();

        let entry = diag.history().back().unwrap();
        assert!(entry.elapsed > entry.p2);
        assert!(matches!(entry.outcome, Outcome::Positive(_)));
        assert!(entry
            .frames
            .iter()
            .any(|frame| frame.direction == Direction::Rx && frame.data[0] >> 4 == 1));
    }

    #[test]
    fn unknown_did_shows_named_nrc() {
        let mut diag = Diagnostics::new();
        diag.submit_form(&read_form("DEAD")).unwrap();
        assert_eq!(
            diag.history()[0].outcome,
            Outcome::Negative {
                code: 0x31,
                name: "Request out of range".into()
            }
        );
        assert_eq!(diag.history()[0].response_bytes, [0x7f, 0x22, 0x31]);
    }

    #[test]
    fn write_is_blocked_without_authorization_and_allowed_in_extended_session() {
        let mut diag = Diagnostics::new();
        let write = FormState {
            service: Service::WriteDid,
            write_did: "0100".into(),
            data: "09 09 09".into(),
            ..FormState::default()
        };
        diag.submit_form(&write).unwrap();
        let blocked = &diag.history()[0];
        assert!(
            matches!(&blocked.outcome, Outcome::Blocked(m) if m.contains("Allow state-changing"))
        );
        assert!(blocked.frames.is_empty(), "nothing may be sent");
        assert_eq!(blocked.request_bytes, [0x2e, 0x01, 0x00, 9, 9, 9]);

        diag.set_allow_state_changing(true);
        // Default session: the server refuses with NRC 0x7F.
        diag.submit_form(&write).unwrap();
        assert!(matches!(
            diag.history()[1].outcome,
            Outcome::Negative { code: 0x7f, .. }
        ));
        let session = FormState {
            service: Service::SessionControl,
            session: SessionType::Extended,
            ..FormState::default()
        };
        diag.submit_form(&session).unwrap();
        diag.submit_form(&write).unwrap();
        let written = &diag.history()[3];
        assert!(
            matches!(written.outcome, Outcome::Positive(_)),
            "{written:?}"
        );
        assert_eq!(written.pending_count, 1);
        assert_eq!(written.p2_used(), written.p2_star);
        let did = diag.dids().into_iter().find(|d| d.did == 0x0100).unwrap();
        assert_eq!(did.data, [9, 9, 9]);
    }

    #[test]
    fn blocked_reason_matches_the_send_gate_without_sending() {
        let mut diag = Diagnostics::new();
        let write = FormState {
            service: Service::WriteDid,
            write_did: "0100".into(),
            data: "01".into(),
            ..FormState::default()
        };
        let request = write.build().unwrap();
        let reason = diag
            .blocked_reason(&request)
            .expect("write needs authorization");
        assert!(reason.contains("Allow state-changing"), "{reason}");
        assert!(
            !reason.starts_with("Blocked"),
            "outcome text adds the prefix"
        );
        assert!(diag.history().is_empty(), "checking must not send");
        let read = request_from_bytes(&[0x22, 0xf1, 0x90]).unwrap();
        assert_eq!(diag.blocked_reason(&read), None);
        diag.set_allow_state_changing(true);
        assert_eq!(diag.blocked_reason(&request), None);
        let raw = request_from_bytes(&[0x85, 0x01]).unwrap();
        assert!(diag
            .blocked_reason(&raw)
            .is_some_and(|m| m.contains("Allow unmodelled raw services")));
    }

    #[test]
    fn session_labels_are_readable() {
        assert_eq!(session_label(SessionType::Default), "Default");
        assert_eq!(session_label(SessionType::Programming), "Programming");
        assert_eq!(session_label(SessionType::Extended), "Extended");
        assert_eq!(session_label(SessionType::Other(0x40)), "0x40");
    }

    #[test]
    fn raw_unmodelled_service_needs_its_own_authorization() {
        let mut diag = Diagnostics::new();
        diag.submit_raw("85 01").unwrap();
        assert!(matches!(diag.history()[0].outcome, Outcome::Blocked(_)));
        diag.set_allow_raw(true);
        diag.submit_raw("85 01").unwrap();
        assert!(!matches!(diag.history()[1].outcome, Outcome::Blocked(_)));
    }

    #[test]
    fn request_from_bytes_maps_known_layouts_and_falls_back_to_raw() {
        assert_eq!(
            request_from_bytes(&[0x10, 0x83]).unwrap(),
            Request::SessionControl {
                session: SessionType::Extended,
                suppress_positive_response: true
            }
        );
        assert_eq!(
            request_from_bytes(&[0x11, 0x81]).unwrap(),
            Request::EcuReset {
                reset: ResetType::Hard,
                suppress_positive_response: true
            }
        );
        assert_eq!(
            request_from_bytes(&[0x3e, 0x80]).unwrap(),
            Request::TesterPresent {
                suppress_positive_response: true
            }
        );
        assert!(matches!(
            request_from_bytes(&[0x22, 0xf1, 0x90, 0xf1]).unwrap(),
            Request::Raw { sid: 0x22, .. }
        ));
        assert!(matches!(
            request_from_bytes(&[0x2e, 0x01, 0x00]).unwrap(),
            Request::Raw { sid: 0x2e, .. }
        ));
    }

    #[test]
    fn too_many_form_dids_are_rejected() {
        let form = FormState {
            did: "F190 ".repeat(MAX_FORM_DIDS + 1),
            ..FormState::default()
        };
        assert!(form.build().is_err());
    }

    #[test]
    fn dtc_read_and_clear() {
        let mut diag = Diagnostics::new();
        let read = FormState {
            service: Service::ReadDtc,
            dtc_sub: DtcSub::ByMask,
            mask: "08".into(),
            ..FormState::default()
        };
        diag.submit_form(&read).unwrap();
        assert!(matches!(&diag.history()[0].outcome, Outcome::Positive(t) if t.contains("012345")));
        let clear = FormState {
            service: Service::ClearDtc,
            ..FormState::default()
        };
        diag.submit_form(&clear).unwrap();
        assert!(matches!(diag.history()[1].outcome, Outcome::Blocked(_)));
        diag.set_allow_state_changing(true);
        diag.submit_form(&clear).unwrap();
        assert!(matches!(diag.history()[2].outcome, Outcome::Positive(_)));
        assert!(diag.dtcs().is_empty());
    }

    #[test]
    fn dtcs_are_named_and_their_status_is_explained() {
        assert_eq!(dtc_label(0x012345), "P0123-45");
        assert_eq!(dtc_label(0xc10028), "U0100-28");
        assert_eq!(dtc_status_text(0x09), "failed now, confirmed");
        assert_eq!(dtc_status_text(0), "no bit set");
        let mut diag = Diagnostics::new();
        diag.submit_raw("19 02 08").unwrap();
        assert_eq!(diag.history()[0].dtcs.len(), 3);
    }

    #[test]
    fn suppressed_tester_present_has_no_response() {
        let mut diag = Diagnostics::new();
        diag.submit_raw("3E 80").unwrap();
        assert_eq!(diag.history()[0].outcome, Outcome::Suppressed);
    }

    #[test]
    fn history_is_bounded() {
        let mut diag = Diagnostics::new();
        for _ in 0..HISTORY_LIMIT + 10 {
            diag.submit_raw("3E 00").unwrap();
        }
        assert_eq!(diag.history().len(), HISTORY_LIMIT);
        assert_eq!(diag.history().front().unwrap().number, 11);
        assert_eq!(
            diag.history().back().unwrap().number,
            HISTORY_LIMIT as u64 + 10
        );
    }

    #[test]
    fn bad_input_is_rejected_without_panic() {
        let mut diag = Diagnostics::new();
        for text in ["", "2", "22 F1 9", "zz", "0x", "22 F1,90 é", "7F 22"] {
            assert!(diag.submit_raw(text).is_err(), "{text:?}");
        }
        let bad = FormState {
            did: "12345".into(),
            ..FormState::default()
        };
        assert!(diag.submit_form(&bad).is_err());
        let empty_write = FormState {
            service: Service::WriteDid,
            ..FormState::default()
        };
        assert!(diag.submit_form(&empty_write).is_err());
        assert!(diag.history().is_empty());
        assert!(parse_hex_bytes(&"AA ".repeat(INPUT_BYTES_LIMIT + 1)).is_err());
        assert_eq!(parse_hex_bytes("0x22,F1 90").unwrap(), [0x22, 0xf1, 0x90]);
    }

    #[test]
    fn frame_list_per_entry_is_bounded() {
        let mut entry = HistoryEntry {
            number: 1,
            link: None,
            service: "x",
            sid: 0,
            request_bytes: vec![],
            response_bytes: vec![],
            outcome: Outcome::Suppressed,
            dtcs: vec![],
            first_reply: None,
            elapsed: Duration::ZERO,
            p2: Duration::ZERO,
            p2_star: Duration::ZERO,
            pending_count: 0,
            frames: vec![],
            frames_dropped: 0,
        };
        let frame = canexus_core::can::CanFrame::new(
            CanId::standard(1).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[0],
        )
        .unwrap();
        for _ in 0..FRAMES_PER_ENTRY_LIMIT + 3 {
            record(&mut entry, Direction::Tx, Duration::ZERO, &frame);
        }
        assert_eq!(entry.frames.len(), FRAMES_PER_ENTRY_LIMIT);
        assert_eq!(entry.frames_dropped, 3);
    }
}
