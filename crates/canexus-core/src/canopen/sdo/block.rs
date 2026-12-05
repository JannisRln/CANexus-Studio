//! Phase-aware CiA 301 block SDO wire codec and bounded transfer engines.
//!
//! Control and data decoding are deliberately separate: sequence bytes can
//! resemble command specifiers. The owning connection state machine selects
//! the decoder and supplies confirmed transmission results and deadlines.

use super::{Object, Side};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::NodeId,
};

/// Valid number of seven-byte segments in a sub-block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockSize(u8);

impl BlockSize {
    /// Validates the wire range 1 through 127.
    #[must_use]
    pub const fn new(raw: u8) -> Option<Self> {
        match raw {
            1..=127 => Some(Self(raw)),
            _ => None,
        }
    }

    /// Wire value.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// Acknowledged contiguous prefix and next sub-block size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ack {
    /// Last contiguous accepted sequence; zero requests a full repeat.
    pub sequence: u8,
    /// Segment limit for the next sub-block.
    pub next_size: BlockSize,
}

/// Final padding and CRC (zero when CRC was not negotiated).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct End {
    /// Number of unused bytes in the last seven-byte segment, 0..=7.
    pub unused: u8,
    /// CRC-16/CCITT over meaningful application bytes.
    pub crc: u16,
}

/// One data segment, interpreted only in a block data phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Segment {
    /// Sequence 1..=127, restarting after each acknowledged sub-block.
    pub sequence: u8,
    /// Last segment of the entire transfer.
    pub last: bool,
    /// Seven wire bytes, including any final padding.
    pub bytes: [u8; 7],
}

/// Typed block control frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control {
    /// Client initiates block download.
    DownloadRequest {
        object: Object,
        size: Option<u32>,
        crc: bool,
    },
    /// Server accepts block download.
    DownloadResponse {
        object: Object,
        block_size: BlockSize,
        crc: bool,
    },
    /// Client initiates block upload, optionally requesting a mode switch.
    UploadRequest {
        object: Object,
        block_size: BlockSize,
        crc: bool,
        threshold: u8,
    },
    /// Server accepts block upload.
    UploadResponse {
        object: Object,
        size: Option<u32>,
        crc: bool,
    },
    /// Client starts upload data phase.
    UploadStart,
    /// Receiver acknowledges a sub-block.
    Ack(Ack),
    /// Sender supplies final padding and optional CRC.
    End(End),
    /// Receiver confirms end of block transfer.
    EndAck,
    /// Either endpoint aborts the addressed transfer.
    Abort(Object, u32),
}

/// Codec and bounded data-engine errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid frame length.
    Length(u8),
    /// Control command or reserved field is invalid for this phase/direction.
    Command(u8),
    /// Invalid sub-block size.
    InvalidBlockSize(u8),
    /// Invalid segment/acknowledgement sequence.
    Sequence(u8),
    /// Final padding is outside the seven-byte wire segment.
    Padding(u8),
    /// Operation not allowed in the current data phase.
    Phase,
    /// Payload exceeds the explicit bound.
    Capacity,
    /// Buffer allocation failed.
    Allocation,
    /// Sender data changed length or received size differs from declared size.
    Size,
    /// More incomplete sub-blocks than the configured retry limit.
    RetryLimit,
    /// Final CRC differs from the computed application CRC.
    Crc { expected: u16, actual: u16 },
    /// CRC is nonzero even though CRC was not negotiated.
    UnexpectedCrc,
    /// Frame construction invariant failed.
    Encode,
}

/// CRC-16/CCITT (polynomial 0x1021, initial zero, no reflection or XOR).
#[must_use]
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn block_size(raw: u8) -> Result<BlockSize, Error> {
    BlockSize::new(raw).ok_or(Error::InvalidBlockSize(raw))
}

fn zero(command: u8, data: &[u8]) -> Result<(), Error> {
    if data.iter().any(|byte| *byte != 0) {
        return Err(Error::Command(command));
    }
    Ok(())
}

fn addressed(command: u8, object: Object) -> [u8; 8] {
    let [low, high] = object.index.to_le_bytes();
    [command, low, high, object.subindex, 0, 0, 0, 0]
}

fn frame(node: NodeId, side: Side, data: &[u8; 8]) -> Result<CanFrame, Error> {
    let base = match side {
        Side::Client => 0x600,
        Side::Server => 0x580,
    };
    let id = CanId::standard(base + u16::from(node.get())).ok_or(Error::Encode)?;
    CanFrame::new(id, CanFrameFlags::CLASSIC, 8, data).map_err(|_| Error::Encode)
}

fn check_frame(frame: &CanFrame) -> Result<Option<(NodeId, Side)>, Error> {
    let Some(endpoint) = super::endpoint(frame) else {
        return Ok(None);
    };
    if frame.data_len() != 8 {
        return Err(Error::Length(frame.data_len()));
    }
    Ok(Some(endpoint))
}

impl Control {
    /// Encodes a block control message for the selected wire endpoint.
    pub fn encode(self, node: NodeId, side: Side) -> Result<CanFrame, Error> {
        let data = match (side, self) {
            (Side::Client, Self::DownloadRequest { object, size, crc })
            | (Side::Server, Self::UploadResponse { object, size, crc }) => {
                let mut data = addressed(
                    0xc0 | (u8::from(crc) << 2) | (u8::from(size.is_some()) << 1),
                    object,
                );
                if let Some(size) = size {
                    data[4..].copy_from_slice(&size.to_le_bytes());
                }
                data
            }
            (
                Side::Server,
                Self::DownloadResponse {
                    object,
                    block_size,
                    crc,
                },
            ) => {
                let mut data = addressed(0xa0 | (u8::from(crc) << 2), object);
                data[4] = block_size.get();
                data
            }
            (
                Side::Client,
                Self::UploadRequest {
                    object,
                    block_size,
                    crc,
                    threshold,
                },
            ) => {
                let mut data = addressed(0xa0 | (u8::from(crc) << 2), object);
                data[4] = block_size.get();
                data[5] = threshold;
                data
            }
            (Side::Client, Self::UploadStart) => [0xa3, 0, 0, 0, 0, 0, 0, 0],
            (_, Self::Ack(ack)) => {
                if ack.sequence > 127 {
                    return Err(Error::Sequence(ack.sequence));
                }
                [0xa2, ack.sequence, ack.next_size.get(), 0, 0, 0, 0, 0]
            }
            (_, Self::End(end)) => {
                if end.unused > 7 {
                    return Err(Error::Padding(end.unused));
                }
                let [low, high] = end.crc.to_le_bytes();
                [0xc1 | (end.unused << 2), low, high, 0, 0, 0, 0, 0]
            }
            (_, Self::EndAck) => [0xa1, 0, 0, 0, 0, 0, 0, 0],
            (_, Self::Abort(object, code)) => {
                let mut data = addressed(0x80, object);
                data[4..].copy_from_slice(&code.to_le_bytes());
                data
            }
            _ => return Err(Error::Phase),
        };
        frame(node, side, &data)
    }
}

/// Decodes only a control-phase frame on the default SDO connection.
pub fn decode_control(frame: &CanFrame) -> Result<Option<(NodeId, Side, Control)>, Error> {
    let Some((node, side)) = check_frame(frame)? else {
        return Ok(None);
    };
    let bytes = frame.data();
    let command = bytes[0];
    let object = Object {
        index: u16::from_le_bytes([bytes[1], bytes[2]]),
        subindex: bytes[3],
    };
    let value = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let crc = command & 4 != 0;
    let control = match command {
        0x80 => Control::Abort(object, value),
        0xc0 | 0xc2 | 0xc4 | 0xc6 => {
            let size = (command & 2 != 0).then_some(value);
            if size.is_none() {
                zero(command, &bytes[4..])?;
            }
            match side {
                Side::Client => Control::DownloadRequest { object, size, crc },
                Side::Server => Control::UploadResponse { object, size, crc },
            }
        }
        0xa0 | 0xa4 => {
            let block_size = block_size(bytes[4])?;
            match side {
                Side::Client => {
                    zero(command, &bytes[6..])?;
                    Control::UploadRequest {
                        object,
                        block_size,
                        crc,
                        threshold: bytes[5],
                    }
                }
                Side::Server => {
                    zero(command, &bytes[5..])?;
                    Control::DownloadResponse {
                        object,
                        block_size,
                        crc,
                    }
                }
            }
        }
        0xa3 if side == Side::Client => {
            zero(command, &bytes[1..])?;
            Control::UploadStart
        }
        0xa2 => {
            zero(command, &bytes[3..])?;
            if bytes[1] > 127 {
                return Err(Error::Sequence(bytes[1]));
            }
            Control::Ack(Ack {
                sequence: bytes[1],
                next_size: block_size(bytes[2])?,
            })
        }
        0xa1 => {
            zero(command, &bytes[1..])?;
            Control::EndAck
        }
        command if command & 0xe3 == 0xc1 => {
            zero(command, &bytes[3..])?;
            Control::End(End {
                unused: (command >> 2) & 7,
                crc: u16::from_le_bytes([bytes[1], bytes[2]]),
            })
        }
        _ => return Err(Error::Command(command)),
    };
    Ok(Some((node, side, control)))
}

impl Segment {
    /// Encodes a data-phase frame; sequence zero is never valid.
    pub fn encode(self, node: NodeId, side: Side) -> Result<CanFrame, Error> {
        if !(1..=127).contains(&self.sequence) {
            return Err(Error::Sequence(self.sequence));
        }
        let mut data = [0; 8];
        data[0] = self.sequence | (u8::from(self.last) << 7);
        data[1..].copy_from_slice(&self.bytes);
        frame(node, side, &data)
    }
}

/// Decodes only a segment-phase frame. The owner handles 0x80 as abort first.
pub fn decode_segment(frame: &CanFrame) -> Result<Option<(NodeId, Side, Segment)>, Error> {
    let Some((node, side)) = check_frame(frame)? else {
        return Ok(None);
    };
    let data = frame.data();
    let sequence = data[0] & 0x7f;
    if sequence == 0 {
        return Err(Error::Sequence(sequence));
    }
    Ok(Some((
        node,
        side,
        Segment {
            sequence,
            last: data[0] & 0x80 != 0,
            bytes: [
                data[1], data[2], data[3], data[4], data[5], data[6], data[7],
            ],
        },
    )))
}

/// Sender state within a negotiated block data transfer.
///
/// The owner supplies the same immutable data to every segment proposal,
/// confirms actual successful TX, and routes ACKs only after the transmitted
/// sub-block. Partial ACKs rewind to the accepted prefix and restart sequence
/// numbering at one, using the newly advertised block size.
pub struct Sender {
    total: usize,
    checksum: u16,
    size: BlockSize,
    max_retries: u32,
    retries: u32,
    acknowledged: usize,
    offset: usize,
    sent: u8,
    last_sent: bool,
    pending: Option<(u8, usize, bool)>,
    end_ready: bool,
}

impl Sender {
    /// Constructs a negotiated sender, computing CRC once when enabled.
    pub fn new(
        data: &[u8],
        max_payload: usize,
        size: BlockSize,
        crc: bool,
        max_retries: u32,
    ) -> Result<Self, Error> {
        if data.len() > max_payload || u32::try_from(data.len()).is_err() {
            return Err(Error::Capacity);
        }
        Ok(Self {
            total: data.len(),
            checksum: if crc { crc16(data) } else { 0 },
            size,
            max_retries,
            retries: 0,
            acknowledged: 0,
            offset: 0,
            sent: 0,
            last_sent: false,
            pending: None,
            end_ready: false,
        })
    }

    /// Only application bytes accepted by a peer's sub-block ACK.
    #[must_use]
    pub const fn acknowledged_bytes(&self) -> usize {
        self.acknowledged
    }

    /// Number of incomplete sub-block retransmissions accepted so far.
    #[must_use]
    pub const fn retries(&self) -> u32 {
        self.retries
    }

    /// Whether a complete transmitted sub-block awaits acknowledgement.
    #[must_use]
    pub fn waiting_ack(&self) -> bool {
        !self.end_ready && (self.last_sent || self.sent == self.size.get())
    }

    /// Proposes a segment at most once until its actual TX is confirmed.
    pub fn propose(&mut self, data: &[u8]) -> Result<Option<Segment>, Error> {
        if data.len() != self.total {
            return Err(Error::Size);
        }
        if self.pending.is_some() || self.waiting_ack() || self.end_ready {
            return Ok(None);
        }
        let remaining = &data[self.offset..];
        let count = remaining.len().min(7);
        let last = remaining.len() <= 7;
        let sequence = self.sent + 1;
        let mut bytes = [0; 7];
        bytes[..count].copy_from_slice(&remaining[..count]);
        self.pending = Some((sequence, count, last));
        Ok(Some(Segment {
            sequence,
            last,
            bytes,
        }))
    }

    /// Confirms a successfully transmitted segment. Wrong confirmations do not
    /// alter the pending segment or confirmed progress.
    pub fn confirm(&mut self, sequence: u8) -> Result<(), Error> {
        let (expected, count, last) = self.pending.ok_or(Error::Phase)?;
        if sequence != expected {
            return Err(Error::Sequence(sequence));
        }
        self.pending = None;
        self.sent = sequence;
        self.offset += count;
        self.last_sent = last;
        Ok(())
    }

    /// Accepts the receiver's contiguous-prefix acknowledgement.
    ///
    /// A partial ACK rewinds unaccepted bytes without duplicating them in
    /// logical progress. The retry budget is total for this transfer.
    pub fn acknowledge(&mut self, ack: Ack) -> Result<(), Error> {
        if !self.waiting_ack() || self.pending.is_some() {
            return Err(Error::Phase);
        }
        if ack.sequence > self.sent {
            return Err(Error::Sequence(ack.sequence));
        }
        let partial = ack.sequence != self.sent;
        if partial && self.retries >= self.max_retries {
            return Err(Error::RetryLimit);
        }
        self.acknowledged += (usize::from(ack.sequence) * 7).min(self.total - self.acknowledged);
        if partial {
            self.retries += 1;
        }
        if !partial && self.last_sent {
            self.end_ready = true;
        }
        self.offset = self.acknowledged;
        self.sent = 0;
        self.last_sent = false;
        self.size = ack.next_size;
        Ok(())
    }

    /// End control data once the final sub-block has been acknowledged.
    #[must_use]
    pub fn end(&self) -> Option<End> {
        if !self.end_ready {
            return None;
        }
        let unused = if self.total == 0 {
            7
        } else {
            (7 - self.total % 7) % 7
        };
        Some(End {
            unused: unused as u8,
            crc: self.checksum,
        })
    }
}

/// Receiver's segment disposition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Received {
    /// Contiguous accepted data; more segments expected.
    Progress,
    /// Duplicate or data after a gap; not appended.
    Ignored,
    /// A block boundary or final marker was observed; prepare an ACK.
    Boundary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReceivePhase {
    Inactive,
    Data,
    Boundary,
    AckPending(Ack),
    End,
    Complete,
}

/// Bounded reusable receiver. Reserves payload plus at most one final padded
/// segment once; no allocation occurs during reception or retransmission.
///
/// Only a contiguous prefix is appended. Data after a gap is ignored until
/// the receiver's partial ACK is confirmed, then numbering restarts at one.
pub struct Receiver {
    capacity: usize,
    buffer: Vec<u8>,
    size: BlockSize,
    declared: Option<usize>,
    crc: bool,
    max_retries: u32,
    retries: u32,
    accepted: u8,
    gap: bool,
    last: bool,
    phase: ReceivePhase,
}

impl Receiver {
    /// Reserves a fixed bounded buffer for repeated exclusive transfers.
    pub fn new(capacity: usize) -> Result<Self, Error> {
        if capacity == 0 || u32::try_from(capacity).is_err() {
            return Err(Error::Capacity);
        }
        let reserve = capacity.checked_add(7).ok_or(Error::Capacity)?;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(reserve)
            .map_err(|_| Error::Allocation)?;
        Ok(Self {
            capacity,
            buffer,
            size: BlockSize(1),
            declared: None,
            crc: false,
            max_retries: 0,
            retries: 0,
            accepted: 0,
            gap: false,
            last: false,
            phase: ReceivePhase::Inactive,
        })
    }

    /// Starts a negotiated transfer without allocating. Discards previous data.
    pub fn start(
        &mut self,
        size: BlockSize,
        declared: Option<u32>,
        crc: bool,
        max_retries: u32,
    ) -> Result<(), Error> {
        self.reset();
        let declared = declared.map(|size| size as usize);
        if declared.is_some_and(|size| size > self.capacity) {
            return Err(Error::Capacity);
        }
        self.size = size;
        self.declared = declared;
        self.crc = crc;
        self.max_retries = max_retries;
        self.retries = 0;
        self.accepted = 0;
        self.gap = false;
        self.last = false;
        self.phase = ReceivePhase::Data;
        Ok(())
    }

    /// Clears all uncommitted data and any prior completion.
    pub fn reset(&mut self) {
        self.phase = ReceivePhase::Inactive;
        self.buffer.clear();
    }

    /// Receives data in sequence; gaps are retained as partial-ACK evidence.
    pub fn push(&mut self, segment: Segment) -> Result<Received, Error> {
        if self.phase != ReceivePhase::Data {
            return Err(Error::Phase);
        }
        if segment.sequence == 0 || segment.sequence > self.size.get() {
            return Err(Error::Sequence(segment.sequence));
        }
        let contiguous = !self.gap && segment.sequence == self.accepted + 1;
        if contiguous {
            let max = self.declared.unwrap_or(self.capacity);
            let limit = if segment.last {
                max.saturating_add(7)
            } else {
                max
            };
            if self.buffer.len().saturating_add(7) > limit {
                return Err(Error::Capacity);
            }
            self.buffer.extend_from_slice(&segment.bytes);
            self.accepted = segment.sequence;
            self.last = segment.last;
        } else if segment.sequence > self.accepted {
            self.gap = true;
        }
        if segment.last || segment.sequence == self.size.get() {
            self.phase = ReceivePhase::Boundary;
            Ok(Received::Boundary)
        } else if contiguous {
            Ok(Received::Progress)
        } else {
            Ok(Received::Ignored)
        }
    }

    /// Prepares an ACK at a boundary, or on an explicit sub-block idle timeout.
    /// Calling before a boundary requests retransmission of any missing tail.
    pub fn prepare_ack(&mut self, next_size: BlockSize) -> Result<Ack, Error> {
        if !matches!(self.phase, ReceivePhase::Data | ReceivePhase::Boundary) {
            return Err(Error::Phase);
        }
        let partial = !self.last && self.accepted < self.size.get();
        if partial {
            if self.retries >= self.max_retries {
                return Err(Error::RetryLimit);
            }
            self.retries += 1;
        }
        let ack = Ack {
            sequence: self.accepted,
            next_size,
        };
        self.phase = ReceivePhase::AckPending(ack);
        Ok(ack)
    }

    /// Confirms actual ACK transmission; the next block may then begin.
    pub fn confirm_ack(&mut self, ack: Ack) -> Result<(), Error> {
        if self.phase != ReceivePhase::AckPending(ack) {
            return Err(Error::Phase);
        }
        self.size = ack.next_size;
        self.accepted = 0;
        self.gap = false;
        self.phase = if self.last {
            ReceivePhase::End
        } else {
            ReceivePhase::Data
        };
        Ok(())
    }

    /// Whether the final accepted segment was acknowledged.
    #[must_use]
    pub fn waiting_end(&self) -> bool {
        self.phase == ReceivePhase::End
    }

    /// Validates padding, indicated length, capacity and negotiated CRC.
    /// No application payload becomes visible until every check succeeds.
    pub fn finish(&mut self, end: End) -> Result<(), Error> {
        if self.phase != ReceivePhase::End {
            return Err(Error::Phase);
        }
        let result = self.validate_end(end);
        if result.is_err() {
            self.reset();
        }
        result
    }

    fn validate_end(&mut self, end: End) -> Result<(), Error> {
        if end.unused > 7 {
            return Err(Error::Padding(end.unused));
        }
        let len = self
            .buffer
            .len()
            .checked_sub(usize::from(end.unused))
            .ok_or(Error::Size)?;
        if len > self.capacity || self.declared.is_some_and(|declared| declared != len) {
            return Err(Error::Size);
        }
        if self.crc {
            let expected = crc16(&self.buffer[..len]);
            if expected != end.crc {
                return Err(Error::Crc {
                    expected,
                    actual: end.crc,
                });
            }
        } else if end.crc != 0 {
            return Err(Error::UnexpectedCrc);
        }
        self.buffer.truncate(len);
        self.phase = ReceivePhase::Complete;
        Ok(())
    }

    /// Validated completed application bytes, never the incomplete prefix.
    #[must_use]
    pub fn completed(&self) -> Option<&[u8]> {
        (self.phase == ReceivePhase::Complete).then_some(self.buffer.as_slice())
    }

    /// Total partial acknowledgements generated in this transfer.
    #[must_use]
    pub const fn retries(&self) -> u32 {
        self.retries
    }
}

/// Authorized, confirmation-driven block upload and download client.
pub mod client;
