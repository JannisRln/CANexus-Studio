//! Deterministic ISO-TP transmission planning without a bus or an executor.
//!
//! The caller owns authorization, routing, session identity and actual CAN TX.
//! A frame proposal is never treated as transmitted until explicitly confirmed.

use std::time::Duration;

use super::{decode, Addressing, FlowControl, FlowStatus, ParseError, Pci, SeparationTime};
use canexus_core::can::{
    payload_len_from_dlc, CanFormat, CanFrame, CanFrameError, CanFrameFlags, CanId,
};

/// Optional minimum padding; mandatory CAN FD DLC rounding always uses the byte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Padding {
    /// Use the smallest representable wire length.
    Minimal(u8),
    /// Pad short frames to eight bytes, then use legal CAN FD lengths.
    Eight(u8),
}

impl Padding {
    fn byte(self) -> u8 {
        match self {
            Self::Minimal(byte) | Self::Eight(byte) => byte,
        }
    }

    fn minimum(self) -> usize {
        match self {
            Self::Minimal(_) => 0,
            Self::Eight(_) => 8,
        }
    }
}

/// Invalid link configuration or frame encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    InvalidLink,
    InvalidSeparationTime,
    Frame(CanFrameError),
}

/// Validated outgoing CAN identifier, addressing, wire length and padding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxLink {
    id: CanId,
    addressing: Addressing,
    flags: CanFrameFlags,
    max_dlc: u8,
    wire_len: usize,
    padding: Padding,
}

impl TxLink {
    /// Classic CAN requires DLC 8; FD permits maximum wire lengths 8..=64.
    /// Remote frames and invalid Classic FD flags are rejected.
    pub fn new(
        id: CanId,
        addressing: Addressing,
        flags: CanFrameFlags,
        max_dlc: u8,
        padding: Padding,
    ) -> Result<Self, EncodeError> {
        let wire_len = payload_len_from_dlc(flags.format, max_dlc)
            .filter(|&length| length >= 8)
            .ok_or(EncodeError::InvalidLink)?;
        if flags.remote
            || (flags.format == CanFormat::Classic
                && (flags.bit_rate_switch || flags.error_state_indicator))
        {
            return Err(EncodeError::InvalidLink);
        }
        Ok(Self {
            id,
            addressing,
            flags,
            max_dlc,
            wire_len: usize::from(wire_len),
            padding,
        })
    }

    fn prefix(self, bytes: &mut [u8; 64]) -> usize {
        match self.addressing {
            Addressing::Normal => 0,
            Addressing::Prefix(address) => {
                bytes[0] = address;
                1
            }
        }
    }

    fn address_len(self) -> usize {
        usize::from(matches!(self.addressing, Addressing::Prefix(_)))
    }

    fn single_capacity(self) -> usize {
        self.wire_len - self.address_len() - if self.wire_len > 8 { 2 } else { 1 }
    }

    fn frame(self, bytes: &[u8; 64], used: usize) -> Result<CanFrame, EncodeError> {
        let required = used.max(self.padding.minimum());
        let (dlc, length) = (0..=self.max_dlc)
            .filter_map(|dlc| {
                payload_len_from_dlc(self.flags.format, dlc)
                    .map(|length| (dlc, usize::from(length)))
            })
            .find(|&(_, length)| length >= required)
            .ok_or(EncodeError::InvalidLink)?;
        CanFrame::new(self.id, self.flags, dlc, &bytes[..length]).map_err(EncodeError::Frame)
    }

    fn initial(self, data: &[u8], total: u32) -> Result<(CanFrame, usize), EncodeError> {
        let mut bytes = [self.padding.byte(); 64];
        let offset = self.prefix(&mut bytes);
        if data.len() <= self.single_capacity() {
            let header_len = if offset + 1 + data.len() <= 8 {
                bytes[offset] = data.len() as u8;
                1
            } else {
                bytes[offset] = 0;
                bytes[offset + 1] = data.len() as u8;
                2
            };
            let start = offset + header_len;
            let end = start + data.len();
            bytes[start..end].copy_from_slice(data);
            return Ok((self.frame(&bytes, end)?, data.len()));
        }
        let start = if total <= 4095 {
            bytes[offset] = 0x10 | ((total >> 8) as u8);
            bytes[offset + 1] = total as u8;
            offset + 2
        } else {
            bytes[offset] = 0x10;
            bytes[offset + 1] = 0;
            bytes[offset + 2..offset + 6].copy_from_slice(&total.to_be_bytes());
            offset + 6
        };
        let count = self.wire_len - start;
        bytes[start..self.wire_len].copy_from_slice(&data[..count]);
        Ok((self.frame(&bytes, self.wire_len)?, count))
    }

    fn consecutive(self, sequence: u8, data: &[u8]) -> Result<(CanFrame, usize), EncodeError> {
        let mut bytes = [self.padding.byte(); 64];
        let offset = self.prefix(&mut bytes);
        bytes[offset] = 0x20 | sequence;
        let start = offset + 1;
        let count = data.len().min(self.wire_len - start);
        bytes[start..start + count].copy_from_slice(&data[..count]);
        Ok((self.frame(&bytes, start + count)?, count))
    }

    /// Builds a flow control frame for a separately authorized receiver.
    ///
    /// Reserved or nonrepresentable separation times are rejected, not clamped.
    pub fn flow_control(self, control: FlowControl) -> Result<CanFrame, EncodeError> {
        let separation = match control.separation_time {
            SeparationTime::Milliseconds(value) if value <= 127 => value,
            SeparationTime::Microseconds(value)
                if (100..=900).contains(&value) && value.is_multiple_of(100) =>
            {
                0xf0 + (value / 100) as u8
            }
            _ => return Err(EncodeError::InvalidSeparationTime),
        };
        let status = match control.status {
            FlowStatus::ContinueToSend => 0,
            FlowStatus::Wait => 1,
            FlowStatus::Overflow => 2,
        };
        let mut bytes = [self.padding.byte(); 64];
        let offset = self.prefix(&mut bytes);
        bytes[offset] = 0x30 | status;
        bytes[offset + 1] = control.block_size;
        bytes[offset + 2] = separation;
        self.frame(&bytes, offset + 3)
    }
}

/// Per-transfer settings. Times are supplied by the owning monotonic scheduler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxConfig {
    pub link: TxLink,
    pub flow_id: CanId,
    pub flow_addressing: Addressing,
    /// Maximum application message size, in addition to the wire u32 limit.
    pub max_payload: usize,
    pub flow_timeout: Duration,
    pub confirmation_timeout: Duration,
    /// Maximum accepted consecutive WAIT frames per flow-control interval.
    pub max_wait_frames: u8,
}

/// Explicit transmission failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxError {
    InvalidConfig,
    EmptyPayload,
    PayloadTooLarge,
    Encode(EncodeError),
    FlowFrame(ParseError),
    FlowFormatChanged,
    ReservedSeparationTime(u8),
    FlowOverflow,
    WaitLimit,
    FlowTimeout,
    ConfirmationTimeout,
    ClockRegressed,
    NoPendingFrame,
    WrongConfirmation,
    Cancelled,
}

/// Externally observable transfer phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Ready,
    WaitingConfirmation,
    WaitingFlowControl,
    Complete,
    Failed(TxError),
}

/// One scheduler action. Frame indexes are scoped to this transfer instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Poll {
    Frame { index: u32, frame: CanFrame },
    Pending,
    Complete,
}

#[derive(Clone, Copy)]
enum Phase {
    Ready,
    Confirm { count: usize, since: Duration },
    Flow { since: Duration, waits: u8 },
    Complete,
    Failed(TxError),
}

/// Single-message, allocation-free transmission state machine.
///
/// Borrows the payload until completion. The caller must serialize operations
/// and route received flow control by source, channel, direction and generation
/// before calling this object. No hardware writes or implicit retries occur.
pub struct SendTransfer<B> {
    config: TxConfig,
    data: B,
    total: u32,
    sent: usize,
    index: u32,
    sequence: u8,
    phase: Phase,
    last_time: Duration,
    last_cf: Option<Duration>,
    separation: Duration,
    block_left: Option<u8>,
}

/// Compatibility alias for a sender borrowing the caller's message.
pub type Sender<'a> = SendTransfer<&'a [u8]>;

impl<B: AsRef<[u8]>> SendTransfer<B> {
    /// Creates a transfer without emitting a frame.
    pub fn new(config: TxConfig, data: B, now: Duration) -> Result<Self, TxError> {
        if config.max_payload == 0
            || config.flow_timeout.is_zero()
            || config.confirmation_timeout.is_zero()
        {
            return Err(TxError::InvalidConfig);
        }
        if data.as_ref().is_empty() {
            return Err(TxError::EmptyPayload);
        }
        let total = u32::try_from(data.as_ref().len()).map_err(|_| TxError::PayloadTooLarge)?;
        if data.as_ref().len() > config.max_payload {
            return Err(TxError::PayloadTooLarge);
        }
        Ok(Self {
            config,
            data,
            total,
            sent: 0,
            index: 0,
            sequence: 1,
            phase: Phase::Ready,
            last_time: now,
            last_cf: None,
            separation: Duration::ZERO,
            block_left: None,
        })
    }

    /// Returns only confirmed application bytes, not queued frame proposals.
    #[must_use]
    pub const fn confirmed_bytes(&self) -> usize {
        self.sent
    }

    #[must_use]
    pub fn status(&self) -> Status {
        match self.phase {
            Phase::Ready => Status::Ready,
            Phase::Confirm { .. } => Status::WaitingConfirmation,
            Phase::Flow { .. } => Status::WaitingFlowControl,
            Phase::Complete => Status::Complete,
            Phase::Failed(error) => Status::Failed(error),
        }
    }

    /// Discards an unfinished transfer. The owner must cancel queued hardware
    /// work separately; already transmitted frames cannot be recalled.
    pub fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Complete | Phase::Failed(_)) {
            self.phase = Phase::Failed(TxError::Cancelled);
        }
    }

    fn fail<T>(&mut self, error: TxError) -> Result<T, TxError> {
        self.phase = Phase::Failed(error);
        Err(error)
    }

    fn check_time(&mut self, now: Duration) -> Result<(), TxError> {
        match self.phase {
            Phase::Failed(error) => return Err(error),
            Phase::Complete => return Ok(()),
            _ => {}
        }
        if now < self.last_time {
            return self.fail(TxError::ClockRegressed);
        }
        self.last_time = now;
        match self.phase {
            Phase::Confirm { since, .. } if now - since >= self.config.confirmation_timeout => {
                self.fail(TxError::ConfirmationTimeout)
            }
            Phase::Flow { since, .. } if now - since >= self.config.flow_timeout => {
                self.fail(TxError::FlowTimeout)
            }
            _ => Ok(()),
        }
    }

    /// Proposes at most one frame. A second poll cannot duplicate an unconfirmed
    /// frame. STmin is measured from the preceding confirmed CF.
    ///
    /// Call at timeout boundaries even when no incoming frames arrive.
    pub fn poll(&mut self, now: Duration) -> Result<Poll, TxError> {
        self.check_time(now)?;
        match self.phase {
            Phase::Complete => return Ok(Poll::Complete),
            Phase::Ready => {}
            _ => return Ok(Poll::Pending),
        }
        if self
            .last_cf
            .is_some_and(|last| now - last < self.separation)
        {
            return Ok(Poll::Pending);
        }
        let encoded = if self.sent == 0 {
            self.config.link.initial(self.data.as_ref(), self.total)
        } else {
            self.config
                .link
                .consecutive(self.sequence, &self.data.as_ref()[self.sent..])
        };
        let (frame, count) = match encoded {
            Ok(encoded) => encoded,
            Err(error) => return self.fail(TxError::Encode(error)),
        };
        self.phase = Phase::Confirm { count, since: now };
        Ok(Poll::Frame {
            index: self.index,
            frame,
        })
    }

    /// Confirms actual successful transmission of the proposed frame.
    ///
    /// The timestamp is the owner-observed TX completion, not enqueue time.
    /// Duplicate or wrong indexes never advance the transfer.
    pub fn confirm_sent(&mut self, index: u32, now: Duration) -> Result<(), TxError> {
        self.check_time(now)?;
        let Phase::Confirm { count, .. } = self.phase else {
            return Err(TxError::NoPendingFrame);
        };
        if index != self.index {
            return Err(TxError::WrongConfirmation);
        }
        let initial = self.sent == 0;
        self.sent += count;
        self.index += 1;
        if self.sent == self.data.as_ref().len() {
            self.phase = Phase::Complete;
        } else if initial {
            self.phase = Phase::Flow {
                since: now,
                waits: 0,
            };
        } else {
            self.last_cf = Some(now);
            self.sequence = (self.sequence + 1) & 0x0f;
            if let Some(left) = &mut self.block_left {
                *left -= 1;
            }
            self.phase = if self.block_left == Some(0) {
                Phase::Flow {
                    since: now,
                    waits: 0,
                }
            } else {
                Phase::Ready
            };
        }
        Ok(())
    }

    /// Consumes FC only while waiting and only on the configured peer route.
    ///
    /// Unrelated identifiers, address bytes and non-FC PCI are ignored.
    /// Malformed matching frames fail closed. WAIT restarts the FC timeout
    /// within a finite configured count; overflow and reserved STmin abort.
    pub fn on_flow_control(&mut self, frame: &CanFrame, now: Duration) -> Result<bool, TxError> {
        self.check_time(now)?;
        let Phase::Flow { waits, .. } = self.phase else {
            return Ok(false);
        };
        if frame.id() != self.config.flow_id {
            return Ok(false);
        }
        let control = match decode(frame, self.config.flow_addressing) {
            Ok(Pci::FlowControl(control)) => control,
            Ok(_) | Err(ParseError::AddressMismatch) => return Ok(false),
            Err(error) => return self.fail(TxError::FlowFrame(error)),
        };
        if frame.flags().format != self.config.link.flags.format {
            return self.fail(TxError::FlowFormatChanged);
        }
        match control.status {
            FlowStatus::Overflow => return self.fail(TxError::FlowOverflow),
            FlowStatus::Wait => {
                if waits >= self.config.max_wait_frames {
                    return self.fail(TxError::WaitLimit);
                }
                self.phase = Phase::Flow {
                    since: now,
                    waits: waits + 1,
                };
            }
            FlowStatus::ContinueToSend => {
                self.separation = match control.separation_time {
                    SeparationTime::Milliseconds(value) => Duration::from_millis(u64::from(value)),
                    SeparationTime::Microseconds(value) => Duration::from_micros(u64::from(value)),
                    SeparationTime::Reserved(value) => {
                        return self.fail(TxError::ReservedSeparationTime(value));
                    }
                };
                self.block_left = (control.block_size != 0).then_some(control.block_size);
                self.phase = Phase::Ready;
            }
        }
        Ok(true)
    }
}
