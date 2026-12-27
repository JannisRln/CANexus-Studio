//! Passive CANopen CC default SDO upload/download reconstruction.
//!
//! One monitor belongs to one source, channel, server and capture epoch.
//! It never sends requests or changes an Object Dictionary. Block transfers
//! and non-default SDO COB-IDs are outside this module's scope.

use super::{Evidence, NodeId};
use crate::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, Observed},
    SourceId,
};
use std::time::Duration;

/// Object Dictionary address, independent of the object's data type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Object {
    /// Little-endian object index on the wire.
    pub index: u16,
    /// Object subindex.
    pub subindex: u8,
}

/// Direction from the SDO client's perspective.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Read from the server.
    Upload,
    /// Write to the server.
    Download,
}

/// Direction on the default SDO connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    /// Client to server.
    Client,
    /// Server to client.
    Server,
}

/// Initiation payload and transfer mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Four wire bytes; absent size means the meaningful length is unknown.
    Expedited {
        /// Bytes in wire order, including any unused bytes.
        bytes: [u8; 4],
        /// Number of meaningful bytes, when indicated by the sender.
        size: Option<u8>,
    },
    /// A segmented transfer with optional indicated total byte count.
    Segmented(Option<u32>),
}

/// Decoded SDO message; padding bytes outside the indicated size are ignored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Message {
    /// Client read request.
    UploadRequest(Object),
    /// Client write initiation.
    DownloadRequest(Object, Mode),
    /// Server read initiation response.
    UploadResponse(Object, Mode),
    /// Server write initiation acknowledgement.
    DownloadResponse(Object),
    /// Client requests the next upload segment.
    UploadSegmentRequest(bool),
    /// Server acknowledges a download segment.
    DownloadSegmentResponse(bool),
    /// Data segment (client download or server upload).
    Segment {
        /// Alternating toggle bit, initially false.
        toggle: bool,
        /// Last segment indication.
        last: bool,
        /// Raw segment bytes.
        bytes: [u8; 7],
        /// Number of meaningful bytes.
        size: u8,
    },
    /// Transfer aborted by either endpoint; raw code is preserved.
    Abort(Object, u32),
    /// Block transfer commands require a separate state machine.
    Unsupported(u8),
}

/// One decoded frame on a predefined SDO connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Frame {
    /// Default SDO server node.
    pub node: NodeId,
    /// Wire direction, not the capture adapter's RX/TX direction.
    pub side: Side,
    /// Decoded protocol contents.
    pub message: Message,
}

/// Malformed frame on a default SDO connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// SDO frames require exactly eight bytes.
    InvalidLength(u8),
    /// Command or reserved command bits are invalid for this direction.
    InvalidCommand(u8),
}

/// Node and wire direction of a frame on a default SDO connection.
pub(crate) fn endpoint(frame: &CanFrame) -> Option<(NodeId, Side)> {
    if frame.id().is_extended()
        || frame.flags().format != CanFormat::Classic
        || frame.flags().remote
    {
        return None;
    }
    let raw = frame.id().raw();
    let (node, side) = match raw {
        0x581..=0x5ff => (raw - 0x580, Side::Server),
        0x601..=0x67f => (raw - 0x600, Side::Client),
        _ => return None,
    };
    Some((NodeId::new(node as u8)?, side))
}

fn mode(command: u8, bytes: [u8; 4]) -> Result<Mode, DecodeError> {
    let expedited = command & 2 != 0;
    let indicated = command & 1 != 0;
    let unused = (command >> 2) & 3;
    if command & 0x10 != 0 || ((!expedited || !indicated) && unused != 0) {
        return Err(DecodeError::InvalidCommand(command));
    }
    if expedited {
        Ok(Mode::Expedited {
            bytes,
            size: indicated.then_some(4 - unused),
        })
    } else {
        Ok(Mode::Segmented(
            indicated.then_some(u32::from_le_bytes(bytes)),
        ))
    }
}

fn require_zero(command: u8, bytes: &[u8]) -> Result<(), DecodeError> {
    if bytes.iter().any(|byte| *byte != 0) {
        return Err(DecodeError::InvalidCommand(command));
    }
    Ok(())
}

/// Decodes a standard Classic CAN default SDO frame without allocation.
///
/// Only use this decoder on a configured CANopen network. Other identifiers,
/// extended frames, CAN FD and remote frames are ignored. Required-zero
/// control fields are enforced to avoid false passive completion evidence;
/// unused data bytes are retained or ignored according to the indicated size.
pub fn decode(frame: &CanFrame) -> Result<Option<Frame>, DecodeError> {
    let Some((node, side)) = endpoint(frame) else {
        return Ok(None);
    };
    if frame.data_len() != 8 {
        return Err(DecodeError::InvalidLength(frame.data_len()));
    }
    let data = frame.data();
    let command = data[0];
    let object = Object {
        index: u16::from_le_bytes([data[1], data[2]]),
        subindex: data[3],
    };
    let bytes = [data[4], data[5], data[6], data[7]];
    let message = match (side, command) {
        (_, 0x80) => Message::Abort(object, u32::from_le_bytes(bytes)),
        (Side::Client, 0x40) => {
            require_zero(command, &data[4..])?;
            Message::UploadRequest(object)
        }
        (Side::Client, 0x20..=0x3f) => Message::DownloadRequest(object, mode(command, bytes)?),
        (Side::Server, 0x40..=0x5f) => Message::UploadResponse(object, mode(command, bytes)?),
        (Side::Server, 0x60) => {
            require_zero(command, &data[4..])?;
            Message::DownloadResponse(object)
        }
        (Side::Client, 0x60 | 0x70) => {
            require_zero(command, &data[1..])?;
            Message::UploadSegmentRequest(command & 0x10 != 0)
        }
        (Side::Server, 0x20 | 0x30) => {
            require_zero(command, &data[1..])?;
            Message::DownloadSegmentResponse(command & 0x10 != 0)
        }
        (_, 0x00..=0x1f) => {
            let last = command & 1 != 0;
            let unused = (command >> 1) & 7;
            Message::Segment {
                toggle: command & 0x10 != 0,
                last,
                bytes: [
                    data[1], data[2], data[3], data[4], data[5], data[6], data[7],
                ],
                size: 7 - unused,
            }
        }
        (_, 0xa0..=0xdf) => Message::Unsupported(command),
        _ => return Err(DecodeError::InvalidCommand(command)),
    };
    Ok(Some(Frame {
        node,
        side,
        message,
    }))
}

/// Constructor failure; no partially initialized monitor is returned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// The configured payload capacity is zero.
    ZeroCapacity,
    /// The configured inactivity timeout is zero.
    ZeroTimeout,
    /// The payload reservation failed.
    AllocationFailed,
}

/// Reconstruction failed; protocol errors invalidate the in-flight transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid frame on this connection.
    Decode(DecodeError),
    /// Capture sequence did not increase.
    NonIncreasingSequence,
    /// Caller-provided monotonic time moved backwards.
    TimeRegression,
    /// A pending request expired before a response or progress frame.
    TimedOut,
    /// A transfer cannot be matched safely after loss or protocol failure.
    Desynchronized,
    /// Unexpected message or direction in the current phase.
    UnexpectedMessage,
    /// Initiation response or abort refers to a different object.
    ObjectMismatch,
    /// Segment toggle differs from the expected value.
    ToggleMismatch,
    /// Payload exceeds the configured bound.
    CapacityExceeded,
    /// Indicated size differs from the reconstructed payload length.
    SizeMismatch,
    /// The connection uses a transfer mode not supported by this monitor.
    Unsupported(u8),
}

/// Completion provenance; the payload remains in the monitor's bounded buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Completion {
    /// Original read/write request and object address.
    pub request: Evidence<Object>,
    /// Final response or acknowledgement.
    pub response: Evidence<()>,
    /// Upload or download.
    pub direction: Direction,
    /// Meaningful size; unknown only for expedited transfers without size.
    pub size: Option<usize>,
}

/// Human-readable descriptions of common standardized SDO abort codes.
///
/// Unknown and manufacturer-specific codes are deliberately not interpreted.
#[must_use]
pub const fn abort_description(code: u32) -> Option<&'static str> {
    match code {
        0x0503_0000 => Some("Toggle bit did not alternate"),
        0x0504_0000 => Some("SDO protocol timeout"),
        0x0504_0001 => Some("Invalid command specifier"),
        0x0504_0002 => Some("Invalid block size"),
        0x0504_0003 => Some("Invalid block sequence"),
        0x0504_0004 => Some("Block CRC error"),
        0x0504_0005 => Some("Out of memory"),
        0x0601_0000 => Some("Unsupported access"),
        0x0601_0001 => Some("Read of write-only object"),
        0x0601_0002 => Some("Write of read-only object"),
        0x0602_0000 => Some("Object does not exist"),
        0x0604_0041 => Some("Object cannot be mapped to PDO"),
        0x0604_0042 => Some("PDO mapping exceeds length"),
        0x0604_0043 => Some("Parameter incompatibility"),
        0x0604_0047 => Some("Internal device incompatibility"),
        0x0606_0000 => Some("Hardware access error"),
        0x0607_0010 => Some("Data type or length mismatch"),
        0x0607_0012 => Some("Data length too high"),
        0x0607_0013 => Some("Data length too low"),
        0x0609_0011 => Some("Subindex does not exist"),
        0x0609_0030 => Some("Invalid parameter value"),
        0x0609_0031 => Some("Parameter value too high"),
        0x0609_0032 => Some("Parameter value too low"),
        0x0609_0036 => Some("Maximum less than minimum"),
        0x060a_0023 => Some("SDO connection unavailable"),
        0x0800_0000 => Some("General error"),
        0x0800_0020 => Some("Data cannot be transferred or stored"),
        0x0800_0021 => Some("Transfer prevented by local control"),
        0x0800_0022 => Some("Transfer prevented by device state"),
        0x0800_0023 => Some("Object Dictionary unavailable"),
        0x0800_0024 => Some("No data available"),
        _ => None,
    }
}

/// A matching abort, distinct from a successful transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Abort {
    /// Original request.
    pub request: Evidence<Object>,
    /// Abort frame with raw abort code.
    pub response: Evidence<u32>,
    /// Upload or download.
    pub direction: Direction,
    /// Endpoint which sent the abort.
    pub side: Side,
}

/// Result of processing one observed frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    /// Foreign or unrelated traffic.
    Ignored,
    /// A request began a new transfer.
    Started,
    /// A valid intermediate transfer step.
    Progress,
    /// A server boot-up invalidated old state and restored correlation.
    Restarted,
    /// Transfer completed with a matching response.
    Completed(Completion),
    /// Transfer terminated by a matching abort.
    Aborted(Abort),
    /// No matching request was observed (for example mid-capture).
    Unmatched,
}

#[derive(Clone, Copy)]
enum Phase {
    UploadInit,
    DownloadInit { expedited: bool },
    UploadRequest { toggle: bool },
    UploadData { toggle: bool },
    DownloadData { toggle: bool },
    DownloadAck { toggle: bool, last: bool },
}

#[derive(Clone, Copy)]
struct Transfer {
    request: Evidence<Object>,
    direction: Direction,
    phase: Phase,
    indicated: Option<usize>,
    last_progress: Duration,
}

/// Bounded passive reconstruction of one default SDO connection.
///
/// Storage is reserved at construction and reused. The caller must report
/// source-local capture loss before feeding subsequent observations, and use
/// a new monitor for a verified new connection/capture epoch. An observed
/// boot-up from the configured server also restores correlation. SDO has no
/// transaction identifier: after loss, timeout or protocol violation this
/// monitor deliberately refuses further correlations until a new epoch or
/// observed server boot-up rather than guessing.
/// A completed observation is not authorization or proof of persistent ECU
/// configuration. It only describes the matching messages observed.
pub struct Monitor {
    source: SourceId,
    channel: ChannelId,
    node: NodeId,
    capacity: usize,
    timeout: Duration,
    buffer: Vec<u8>,
    transfer: Option<Transfer>,
    completion: Option<Completion>,
    latest_sequence: Option<u64>,
    latest_time: Option<Duration>,
    desynchronized: bool,
}

impl Monitor {
    /// Reserves a fixed maximum payload size for the lifetime of the monitor.
    pub fn new(
        source: SourceId,
        channel: ChannelId,
        node: NodeId,
        capacity: usize,
        timeout: Duration,
    ) -> Result<Self, ConfigError> {
        if capacity == 0 {
            return Err(ConfigError::ZeroCapacity);
        }
        if timeout.is_zero() {
            return Err(ConfigError::ZeroTimeout);
        }
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(capacity)
            .map_err(|_| ConfigError::AllocationFailed)?;
        Ok(Self {
            source,
            channel,
            node,
            capacity,
            timeout,
            buffer,
            transfer: None,
            completion: None,
            latest_sequence: None,
            latest_time: None,
            desynchronized: false,
        })
    }

    /// The last completed payload, retained until the next transfer or loss.
    ///
    /// For an expedited transfer with unknown meaningful size this returns
    /// all four wire bytes; consult the completion's size before interpreting.
    #[must_use]
    pub fn completed(&self) -> Option<(Completion, &[u8])> {
        self.completion.map(|value| (value, self.buffer.as_slice()))
    }

    /// Reports whether a request is awaiting further protocol frames.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.transfer.is_some()
    }

    /// Reports whether correlations are suspended for this connection epoch.
    #[must_use]
    pub fn is_desynchronized(&self) -> bool {
        self.desynchronized
    }

    fn invalidate(&mut self) {
        self.desynchronized = true;
        self.transfer = None;
        self.completion = None;
        self.buffer.clear();
    }

    /// Reports a known capture gap. Call before subsequent observations.
    pub fn note_loss(&mut self) {
        self.invalidate();
    }

    /// Expires an in-flight transfer at the inclusive inactivity deadline.
    ///
    /// Returns true only on the transition into the timed-out state.
    pub fn expire(&mut self, now: Duration) -> Result<bool, Error> {
        if self.latest_time.is_some_and(|at| now < at) {
            return Err(Error::TimeRegression);
        }
        self.latest_time = Some(now);
        if self
            .transfer
            .is_some_and(|t| now - t.last_progress >= self.timeout)
        {
            self.invalidate();
            return Ok(true);
        }
        Ok(false)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > self.capacity - self.buffer.len() {
            return Err(Error::CapacityExceeded);
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn start_mode(&mut self, mode: Mode) -> Result<(bool, Option<usize>), Error> {
        match mode {
            Mode::Expedited { bytes, size } => {
                let indicated = size.map(usize::from);
                self.append(&bytes[..indicated.unwrap_or(4)])?;
                Ok((true, indicated))
            }
            Mode::Segmented(size) => {
                let indicated = size
                    .map(|size| usize::try_from(size).map_err(|_| Error::CapacityExceeded))
                    .transpose()?;
                if indicated.is_some_and(|size| size > self.capacity) {
                    return Err(Error::CapacityExceeded);
                }
                Ok((false, indicated))
            }
        }
    }

    fn check_object(transfer: Transfer, object: Object) -> Result<(), Error> {
        if transfer.request.value != object {
            return Err(Error::ObjectMismatch);
        }
        Ok(())
    }

    fn check_toggle(expected: bool, actual: bool) -> Result<(), Error> {
        if expected != actual {
            return Err(Error::ToggleMismatch);
        }
        Ok(())
    }

    fn append_segment(
        &mut self,
        transfer: Transfer,
        bytes: &[u8],
        last: bool,
    ) -> Result<(), Error> {
        self.append(bytes)?;
        if let Some(size) = transfer.indicated {
            if self.buffer.len() > size || (last && self.buffer.len() != size) {
                return Err(Error::SizeMismatch);
            }
        }
        Ok(())
    }

    fn finish(
        &mut self,
        transfer: Transfer,
        observation: &Observed<CanFrame>,
        at: Duration,
        size: Option<usize>,
    ) -> Update {
        let completion = Completion {
            request: transfer.request,
            response: Evidence::new(observation, at, ()),
            direction: transfer.direction,
            size,
        };
        self.transfer = None;
        self.completion = Some(completion);
        Update::Completed(completion)
    }

    fn process(
        &mut self,
        frame: Frame,
        observation: &Observed<CanFrame>,
        at: Duration,
    ) -> Result<Update, Error> {
        if let Message::Unsupported(command) = frame.message {
            return Err(Error::Unsupported(command));
        }
        let Some(mut transfer) = self.transfer else {
            let (object, direction, phase, indicated) = match frame.message {
                Message::UploadRequest(object) => {
                    self.buffer.clear();
                    self.completion = None;
                    (object, Direction::Upload, Phase::UploadInit, None)
                }
                Message::DownloadRequest(object, mode) => {
                    self.buffer.clear();
                    self.completion = None;
                    let (expedited, indicated) = self.start_mode(mode)?;
                    (
                        object,
                        Direction::Download,
                        Phase::DownloadInit { expedited },
                        indicated,
                    )
                }
                _ => return Ok(Update::Unmatched),
            };
            self.transfer = Some(Transfer {
                request: Evidence::new(observation, at, object),
                direction,
                phase,
                indicated,
                last_progress: at,
            });
            return Ok(Update::Started);
        };

        if let Message::Abort(object, code) = frame.message {
            Self::check_object(transfer, object)?;
            self.transfer = None;
            self.buffer.clear();
            return Ok(Update::Aborted(Abort {
                request: transfer.request,
                response: Evidence::new(observation, at, code),
                direction: transfer.direction,
                side: frame.side,
            }));
        }

        transfer.phase = match (transfer.phase, frame.side, frame.message) {
            (Phase::UploadInit, Side::Server, Message::UploadResponse(object, mode)) => {
                Self::check_object(transfer, object)?;
                let (expedited, indicated) = self.start_mode(mode)?;
                if expedited {
                    return Ok(self.finish(transfer, observation, at, indicated));
                }
                transfer.indicated = indicated;
                Phase::UploadRequest { toggle: false }
            }
            (
                Phase::DownloadInit { expedited },
                Side::Server,
                Message::DownloadResponse(object),
            ) => {
                Self::check_object(transfer, object)?;
                if expedited {
                    return Ok(self.finish(transfer, observation, at, transfer.indicated));
                }
                Phase::DownloadData { toggle: false }
            }
            (
                Phase::UploadRequest { toggle },
                Side::Client,
                Message::UploadSegmentRequest(actual),
            ) => {
                Self::check_toggle(toggle, actual)?;
                Phase::UploadData { toggle }
            }
            (
                Phase::UploadData { toggle },
                Side::Server,
                Message::Segment {
                    toggle: actual,
                    last,
                    bytes,
                    size,
                },
            ) => {
                Self::check_toggle(toggle, actual)?;
                self.append_segment(transfer, &bytes[..usize::from(size)], last)?;
                if last {
                    return Ok(self.finish(transfer, observation, at, Some(self.buffer.len())));
                }
                Phase::UploadRequest { toggle: !toggle }
            }
            (
                Phase::DownloadData { toggle },
                Side::Client,
                Message::Segment {
                    toggle: actual,
                    last,
                    bytes,
                    size,
                },
            ) => {
                Self::check_toggle(toggle, actual)?;
                self.append_segment(transfer, &bytes[..usize::from(size)], last)?;
                Phase::DownloadAck { toggle, last }
            }
            (
                Phase::DownloadAck { toggle, last },
                Side::Server,
                Message::DownloadSegmentResponse(actual),
            ) => {
                Self::check_toggle(toggle, actual)?;
                if last {
                    return Ok(self.finish(transfer, observation, at, Some(self.buffer.len())));
                }
                Phase::DownloadData { toggle: !toggle }
            }
            _ => return Err(Error::UnexpectedMessage),
        };
        transfer.last_progress = at;
        self.transfer = Some(transfer);
        Ok(Update::Progress)
    }

    /// Consumes one captured observation without changing the raw frame.
    ///
    /// Foreign endpoints are ignored. Invalid sequence/time input leaves
    /// state unchanged. A timeout discards the arriving protocol frame;
    /// malformed or unexpected traffic suspends correlation until the server
    /// is observed booting up or the caller creates a new monitor.
    pub fn observe(
        &mut self,
        observation: &Observed<CanFrame>,
        at: Duration,
    ) -> Result<Update, Error> {
        if observation.id.source != self.source || observation.channel != self.channel {
            return Ok(Update::Ignored);
        }
        let boot_up = matches!(
            super::decode(&observation.value),
            Ok(Some(super::Message::Heartbeat(node, super::Heartbeat::BootUp)))
                if node == self.node
        );
        if !boot_up && endpoint(&observation.value).is_none_or(|(node, _)| node != self.node) {
            return Ok(Update::Ignored);
        }
        if self
            .latest_sequence
            .is_some_and(|sequence| observation.id.sequence <= sequence)
        {
            return Err(Error::NonIncreasingSequence);
        }
        if self.latest_time.is_some_and(|previous| at < previous) {
            return Err(Error::TimeRegression);
        }
        self.latest_sequence = Some(observation.id.sequence);
        if boot_up {
            self.invalidate();
            self.desynchronized = false;
            self.latest_time = Some(at);
            return Ok(Update::Restarted);
        }
        if self.expire(at)? {
            return Err(Error::TimedOut);
        }
        if self.desynchronized {
            return Err(Error::Desynchronized);
        }
        let result = match decode(&observation.value) {
            Ok(Some(frame)) => self.process(frame, observation, at),
            Ok(None) => Ok(Update::Ignored),
            Err(error) => Err(Error::Decode(error)),
        };
        if result.is_err() {
            self.invalidate();
        }
        result
    }
}

/// Confirmed-transmission SDO client planning.
pub mod client;
/// Bounded virtual SDO and NMT node.
pub mod virtual_node;

/// Phase-aware SDO block wire codec and transfer engines.
pub mod block;

/// Shared scheduler lifecycle for one exclusive SDO transaction.
pub mod scheduler;
