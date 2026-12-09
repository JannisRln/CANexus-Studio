//! Bounded passive ISO-TP message reassembly.

use canexus_core::can::{CanFormat, CanFrame, CanId};

use crate::{decode, Addressing, FlowControl, ParseError, Pci};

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
