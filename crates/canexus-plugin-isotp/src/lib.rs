//! Standalone ISO-TP protocol plugin: PCI decoding, reassembly and active transfers.
//!
//! This module does not transmit, schedule, or infer a diagnostic connection.
//! The caller owns routing, capture-gap notification and transport timing.

use canexus_core::can::{CanFormat, CanFrame, CanId};

pub mod plugin;
pub mod receive;
pub mod transmit;
pub mod virtual_link;

/// PCI placement for an already selected CAN identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Addressing {
    /// The PCI begins at the first data byte.
    Normal,
    /// The PCI follows an explicitly configured address byte.
    Prefix(u8),
}

/// Flow status as encoded in a flow control frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowStatus {
    ContinueToSend,
    Wait,
    Overflow,
}

/// Separation-time encoding, including reserved values for passive inspection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeparationTime {
    Milliseconds(u8),
    Microseconds(u16),
    Reserved(u8),
}

impl SeparationTime {
    /// Decodes the wire value without inventing timing for reserved encodings.
    #[must_use]
    pub const fn from_wire(value: u8) -> Self {
        match value {
            0..=0x7f => Self::Milliseconds(value),
            0xf1..=0xf9 => Self::Microseconds((value as u16 - 0xf0) * 100),
            _ => Self::Reserved(value),
        }
    }
}

/// Observed flow control parameters, not authorization to send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlowControl {
    pub status: FlowStatus,
    /// Zero means no subsequent block-size limit.
    pub block_size: u8,
    pub separation_time: SeparationTime,
}

/// Borrowed protocol data. No payload allocation or copying occurs in decoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pci<'a> {
    /// Exact application payload, excluding trailing padding.
    Single(&'a [u8]),
    /// Complete message length and initial application bytes.
    First {
        total_len: u32,
        data: &'a [u8],
    },
    /// Four-bit sequence number and remaining wire bytes, possibly padded.
    Consecutive {
        sequence: u8,
        data: &'a [u8],
    },
    FlowControl(FlowControl),
}

/// Structural decoding errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    RemoteFrame,
    AddressMismatch,
    Truncated,
    InvalidPci(u8),
    InvalidSingleLength,
    InvalidFirstLength,
    InvalidFlowStatus(u8),
}

/// Decodes a data frame with explicit addressing.
///
/// CAN FD frames longer than eight bytes require the escaped single-frame
/// length. A first frame must describe a message that cannot fit in a single
/// frame of the observed wire length. Padding content is not validated.
pub fn decode(frame: &CanFrame, addressing: Addressing) -> Result<Pci<'_>, ParseError> {
    if frame.flags().remote {
        return Err(ParseError::RemoteFrame);
    }
    let wire = frame.data();
    let bytes = match addressing {
        Addressing::Normal => wire,
        Addressing::Prefix(expected) => {
            let (&actual, rest) = wire.split_first().ok_or(ParseError::Truncated)?;
            if actual != expected {
                return Err(ParseError::AddressMismatch);
            }
            rest
        }
    };
    let (&header, rest) = bytes.split_first().ok_or(ParseError::Truncated)?;
    let nibble = header & 0x0f;
    match header >> 4 {
        0 => {
            let (length, data) = if wire.len() > 8 {
                if nibble != 0 {
                    return Err(ParseError::InvalidSingleLength);
                }
                let (&length, data) = rest.split_first().ok_or(ParseError::Truncated)?;
                (usize::from(length), data)
            } else {
                (usize::from(nibble), rest)
            };
            if length == 0 {
                return Err(ParseError::InvalidSingleLength);
            }
            let data = data.get(..length).ok_or(ParseError::InvalidSingleLength)?;
            Ok(Pci::Single(data))
        }
        1 => {
            if wire.len() < 8 {
                return Err(ParseError::InvalidFirstLength);
            }
            let (&low, data) = rest.split_first().ok_or(ParseError::Truncated)?;
            let length = (u32::from(nibble) << 8) | u32::from(low);
            let (total_len, data) = if length == 0 {
                let [a, b, c, d, data @ ..] = data else {
                    return Err(ParseError::Truncated);
                };
                let length = u32::from_be_bytes([*a, *b, *c, *d]);
                if length <= 4095 {
                    return Err(ParseError::InvalidFirstLength);
                }
                (length, data)
            } else {
                (length, data)
            };
            let single_header_len = if wire.len() > 8 { 2 } else { 1 };
            let single_capacity = bytes.len() - single_header_len;
            if total_len <= single_capacity as u32 || data.is_empty() {
                return Err(ParseError::InvalidFirstLength);
            }
            Ok(Pci::First { total_len, data })
        }
        2 => {
            if rest.is_empty() {
                return Err(ParseError::Truncated);
            }
            Ok(Pci::Consecutive {
                sequence: nibble,
                data: rest,
            })
        }
        3 => {
            let [block_size, separation, ..] = rest else {
                return Err(ParseError::Truncated);
            };
            let status = match nibble {
                0 => FlowStatus::ContinueToSend,
                1 => FlowStatus::Wait,
                2 => FlowStatus::Overflow,
                value => return Err(ParseError::InvalidFlowStatus(value)),
            };
            Ok(Pci::FlowControl(FlowControl {
                status,
                block_size: *block_size,
                separation_time: SeparationTime::from_wire(*separation),
            }))
        }
        value => Err(ParseError::InvalidPci(value)),
    }
}

/// Bytes collected for the current incomplete message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Progress {
    pub received: usize,
    pub total: usize,
}

/// Result of observing a CAN frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome<'a> {
    /// Identifier or configured address byte belongs to a different stream.
    Ignored,
    /// A flow control observation does not alter reassembly.
    FlowControl(FlowControl),
    /// Incomplete message; interrupted indicates an earlier abandoned message.
    InProgress {
        progress: Progress,
        interrupted: bool,
    },
    /// Complete application bytes, valid until the next mutable receiver access.
    Complete { data: &'a [u8], interrupted: bool },
}

/// Reassembly failures. Errors discard the current incomplete message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveError {
    Frame(ParseError),
    Capacity { required: u32, available: usize },
    UnexpectedConsecutive,
    Sequence { expected: u8, actual: u8 },
    FrameFormatChanged,
    InvalidConsecutiveLength,
}

#[derive(Clone, Copy)]
struct Pending {
    progress: Progress,
    next_sequence: u8,
    wire_len: u8,
    format: CanFormat,
}

/// Allocation-free passive reassembler for one routed message stream.
///
/// The caller provides the maximum-sized output buffer and must maintain
/// separate receivers for distinct source/channel/direction/session streams.
/// Call reset on capture loss, timeout, or epoch changes. Neither address
/// inference nor active ISO-TP flow control is performed here.
pub struct Reassembler<B> {
    id: CanId,
    addressing: Addressing,
    buffer: B,
    pending: Option<Pending>,
}

/// Compatibility alias for a reassembler borrowing the caller's buffer.
pub type Receiver<'a> = Reassembler<&'a mut [u8]>;

impl<B: AsRef<[u8]> + AsMut<[u8]>> Reassembler<B> {
    /// Creates an empty receiver with a hard message-size limit.
    pub fn new(id: CanId, addressing: Addressing, buffer: B) -> Self {
        Self {
            id,
            addressing,
            buffer,
            pending: None,
        }
    }

    /// Returns incomplete-message progress, if any.
    #[must_use]
    pub fn progress(&self) -> Option<Progress> {
        self.pending.map(|pending| pending.progress)
    }

    /// Discards an incomplete message and returns its progress for loss reporting.
    pub fn reset(&mut self) -> Option<Progress> {
        self.pending.take().map(|pending| pending.progress)
    }

    /// Observes a frame and returns application bytes only on completion.
    ///
    /// An unexpected new start replaces an incomplete message and reports the
    /// interruption. A mismatching identifier or address leaves it unchanged.
    pub fn push(&mut self, frame: &CanFrame) -> Result<Outcome<'_>, ReceiveError> {
        if frame.id() != self.id {
            return Ok(Outcome::Ignored);
        }
        let pci = match decode(frame, self.addressing) {
            Ok(pci) => pci,
            Err(ParseError::AddressMismatch) => return Ok(Outcome::Ignored),
            Err(error) => {
                self.pending = None;
                return Err(ReceiveError::Frame(error));
            }
        };
        match pci {
            Pci::FlowControl(control) => Ok(Outcome::FlowControl(control)),
            Pci::Single(data) => {
                let interrupted = self.pending.take().is_some();
                self.check_capacity(data.len() as u32)?;
                self.buffer.as_mut()[..data.len()].copy_from_slice(data);
                Ok(Outcome::Complete {
                    data: &self.buffer.as_ref()[..data.len()],
                    interrupted,
                })
            }
            Pci::First { total_len, data } => {
                let interrupted = self.pending.take().is_some();
                let total = self.check_capacity(total_len)?;
                self.buffer.as_mut()[..data.len()].copy_from_slice(data);
                let progress = Progress {
                    received: data.len(),
                    total,
                };
                self.pending = Some(Pending {
                    progress,
                    next_sequence: 1,
                    wire_len: frame.data_len(),
                    format: frame.flags().format,
                });
                Ok(Outcome::InProgress {
                    progress,
                    interrupted,
                })
            }
            Pci::Consecutive { sequence, data } => {
                let mut pending = self
                    .pending
                    .take()
                    .ok_or(ReceiveError::UnexpectedConsecutive)?;
                if sequence != pending.next_sequence {
                    return Err(ReceiveError::Sequence {
                        expected: pending.next_sequence,
                        actual: sequence,
                    });
                }
                if frame.flags().format != pending.format {
                    return Err(ReceiveError::FrameFormatChanged);
                }
                let remaining = pending.progress.total - pending.progress.received;
                let wire_len = frame.data_len();
                if wire_len > pending.wire_len
                    || (data.len() < remaining && wire_len != pending.wire_len)
                {
                    return Err(ReceiveError::InvalidConsecutiveLength);
                }
                let count = data.len().min(remaining);
                let end = pending.progress.received + count;
                self.buffer.as_mut()[pending.progress.received..end]
                    .copy_from_slice(&data[..count]);
                if end == pending.progress.total {
                    Ok(Outcome::Complete {
                        data: &self.buffer.as_ref()[..end],
                        interrupted: false,
                    })
                } else {
                    pending.progress.received = end;
                    pending.next_sequence = (pending.next_sequence + 1) & 0x0f;
                    self.pending = Some(pending);
                    Ok(Outcome::InProgress {
                        progress: pending.progress,
                        interrupted: false,
                    })
                }
            }
        }
    }

    fn check_capacity(&self, required: u32) -> Result<usize, ReceiveError> {
        match usize::try_from(required) {
            Ok(length) if length <= self.buffer.as_ref().len() => Ok(length),
            _ => Err(ReceiveError::Capacity {
                required,
                available: self.buffer.as_ref().len(),
            }),
        }
    }
}
