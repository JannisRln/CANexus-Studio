//! Bounded active ISO-TP receive planning.
//!
//! This state machine proposes flow control frames but never writes to a bus.
//! The owner supplies authorized routing, monotonic time and TX confirmations.

use std::time::Duration;

use super::transmit::{EncodeError, TxLink};
use super::{
    decode, Addressing, FlowControl, FlowStatus, Outcome, ParseError, Pci, Progress, Reassembler,
    ReceiveError, SeparationTime,
};
use canexus_core::can::{CanFrame, CanId};

/// Configuration for one receive transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RxConfig {
    pub data_id: CanId,
    pub data_addressing: Addressing,
    /// Outgoing FC link, with the same CAN format as incoming data.
    pub flow_link: TxLink,
    /// Zero permits all remaining CFs without another CTS.
    pub block_size: u8,
    /// Advertised minimum CF separation; scheduling is the sender's duty.
    pub separation_time: SeparationTime,
    /// Maximum time from a block boundary to confirmed FC transmission.
    pub flow_timeout: Duration,
    /// Maximum interval between confirmed CTS and CF, or successive CFs.
    pub consecutive_timeout: Duration,
}

/// Explicit failures of the active receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RxError {
    InvalidConfig,
    Encode(EncodeError),
    Receive(ReceiveError),
    FormatMismatch,
    UnexpectedStart,
    BeforeFlowConfirmation,
    FlowTimeout,
    ConsecutiveTimeout,
    NoPendingFlow,
    WrongConfirmation,
    ClockRegressed,
    Cancelled,
    CaptureGap,
}

/// Receive lifecycle. Complete and Failed are terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RxStatus {
    Ready,
    FlowRequired,
    WaitingFlowConfirmation,
    WaitingConsecutive,
    Complete,
    Failed(RxError),
}

/// Result of a routed incoming frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RxEvent<'a> {
    Ignored,
    InProgress(Progress),
    /// Oversized first frame was rejected; an overflow FC must be sent.
    OverflowRequired {
        required: u32,
        available: usize,
    },
    /// Exact application payload, borrowed until the next mutable access.
    Complete(&'a [u8]),
}

/// One outgoing FC proposal. The index is scoped to this receive instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowPoll {
    Pending,
    Frame { index: u32, frame: CanFrame },
    Complete,
}

#[derive(Clone, Copy)]
enum Phase {
    Ready,
    Flow {
        since: Duration,
        proposed: bool,
        overflow: Option<ReceiveError>,
    },
    Consecutive {
        since: Duration,
        remaining: Option<u8>,
    },
    Complete,
    Failed(RxError),
}

/// A single-message active receiver using a caller-owned bounded buffer.
///
/// Start a new instance for a new transfer/generation. The caller routes source,
/// channel, direction and generation before delivery, and must call abort_gap
/// on capture loss. Input timestamps must use the same monotonic scheduler
/// clock as confirmations. No authorization, retries or physical TX are
/// provided. A completed message is not overwritten by later traffic.
pub struct ReceiveTransfer<B> {
    config: RxConfig,
    receiver: Reassembler<B>,
    cts: CanFrame,
    overflow: CanFrame,
    phase: Phase,
    last_time: Duration,
    index: u32,
}

/// Compatibility alias for an active receiver borrowing the caller's buffer.
pub type ActiveReceiver<'a> = ReceiveTransfer<&'a mut [u8]>;

impl<B: AsRef<[u8]> + AsMut<[u8]>> ReceiveTransfer<B> {
    /// Validates configuration and pre-encodes both possible FC frames.
    ///
    /// The buffer is the exact maximum accepted payload size. A zero-capacity
    /// buffer or zero timeout is invalid. No frame is proposed on construction.
    pub fn new(config: RxConfig, buffer: B, now: Duration) -> Result<Self, RxError> {
        if buffer.as_ref().is_empty()
            || config.flow_timeout.is_zero()
            || config.consecutive_timeout.is_zero()
        {
            return Err(RxError::InvalidConfig);
        }
        let cts = config
            .flow_link
            .flow_control(FlowControl {
                status: FlowStatus::ContinueToSend,
                block_size: config.block_size,
                separation_time: config.separation_time,
            })
            .map_err(RxError::Encode)?;
        let overflow = config
            .flow_link
            .flow_control(FlowControl {
                status: FlowStatus::Overflow,
                block_size: 0,
                separation_time: SeparationTime::Milliseconds(0),
            })
            .map_err(RxError::Encode)?;
        Ok(Self {
            config,
            receiver: Reassembler::new(config.data_id, config.data_addressing, buffer),
            cts,
            overflow,
            phase: Phase::Ready,
            last_time: now,
            index: 0,
        })
    }

    /// Reports the current phase without advancing time.
    #[must_use]
    pub fn status(&self) -> RxStatus {
        match self.phase {
            Phase::Ready => RxStatus::Ready,
            Phase::Flow {
                proposed: false, ..
            } => RxStatus::FlowRequired,
            Phase::Flow { proposed: true, .. } => RxStatus::WaitingFlowConfirmation,
            Phase::Consecutive { .. } => RxStatus::WaitingConsecutive,
            Phase::Complete => RxStatus::Complete,
            Phase::Failed(error) => RxStatus::Failed(error),
        }
    }

    /// Returns partial receive progress only while reassembly is active.
    #[must_use]
    pub fn progress(&self) -> Option<Progress> {
        self.receiver.progress()
    }

    fn fail<T>(&mut self, error: RxError) -> Result<T, RxError> {
        self.receiver.reset();
        self.phase = Phase::Failed(error);
        Err(error)
    }

    /// Stops future proposals. The owner must cancel queued hardware work.
    pub fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Complete | Phase::Failed(_)) {
            let _: Result<(), _> = self.fail(RxError::Cancelled);
        }
    }

    /// Invalidates an unfinished transfer on loss or route-generation change.
    /// Returns discarded progress for the owner's loss reporting.
    pub fn abort_gap(&mut self) -> Option<Progress> {
        if matches!(self.phase, Phase::Complete | Phase::Failed(_)) {
            return None;
        }
        self.phase = Phase::Failed(RxError::CaptureGap);
        self.receiver.reset()
    }

    /// Advances the scheduler clock and checks inclusive timeout boundaries.
    /// Before the first data frame there is no transport receive timeout;
    /// the request/session owner is responsible for that deadline.
    pub fn tick(&mut self, now: Duration) -> Result<(), RxError> {
        match self.phase {
            Phase::Complete => return Ok(()),
            Phase::Failed(error) => return Err(error),
            _ => {}
        }
        if now < self.last_time {
            return self.fail(RxError::ClockRegressed);
        }
        self.last_time = now;
        match self.phase {
            Phase::Flow { since, .. } if now - since >= self.config.flow_timeout => {
                self.fail(RxError::FlowTimeout)
            }
            Phase::Consecutive { since, .. } if now - since >= self.config.consecutive_timeout => {
                self.fail(RxError::ConsecutiveTimeout)
            }
            _ => Ok(()),
        }
    }

    /// Proposes at most one FC for each block boundary.
    ///
    /// A proposal is not permission to transmit and does not open the receive
    /// window. The caller confirms the actual successful transmission.
    pub fn poll_flow(&mut self, now: Duration) -> Result<FlowPoll, RxError> {
        self.tick(now)?;
        match self.phase {
            Phase::Complete => Ok(FlowPoll::Complete),
            Phase::Flow {
                since,
                proposed: false,
                overflow,
            } => {
                self.phase = Phase::Flow {
                    since,
                    proposed: true,
                    overflow,
                };
                Ok(FlowPoll::Frame {
                    index: self.index,
                    frame: if overflow.is_some() {
                        self.overflow
                    } else {
                        self.cts
                    },
                })
            }
            _ => Ok(FlowPoll::Pending),
        }
    }

    /// Confirms a successfully transmitted FC at the owner's TX completion time.
    ///
    /// Wrong or duplicate indexes do not advance state. Confirmed overflow is
    /// terminal and returns the original capacity error; no CF is accepted.
    pub fn confirm_flow(&mut self, index: u32, now: Duration) -> Result<(), RxError> {
        self.tick(now)?;
        let Phase::Flow {
            proposed: true,
            overflow,
            ..
        } = self.phase
        else {
            return Err(RxError::NoPendingFlow);
        };
        if index != self.index {
            return Err(RxError::WrongConfirmation);
        }
        // A message is at most u32::MAX bytes and each CF carries at least
        // one byte; the initial FF consumes bytes before the first FC.
        self.index += 1;
        if let Some(error) = overflow {
            return self.fail(RxError::Receive(error));
        }
        self.phase = Phase::Consecutive {
            since: now,
            remaining: (self.config.block_size != 0).then_some(self.config.block_size),
        };
        Ok(())
    }

    /// Accepts one incoming data frame on the selected route.
    ///
    /// Foreign IDs/address prefixes and valid FC observations are ignored.
    /// Malformed matching frames, unexpected restarts and premature CFs abort.
    /// STmin is advertised, not enforced against capture timestamps. The
    /// receiver does not infer a wire timing violation from scheduler latency.
    pub fn on_frame(&mut self, frame: &CanFrame, now: Duration) -> Result<RxEvent<'_>, RxError> {
        self.tick(now)?;
        if matches!(self.phase, Phase::Complete) || frame.id() != self.config.data_id {
            return Ok(RxEvent::Ignored);
        }
        let pci = match decode(frame, self.config.data_addressing) {
            Ok(Pci::FlowControl(_)) | Err(ParseError::AddressMismatch) => {
                return Ok(RxEvent::Ignored);
            }
            Ok(pci) => pci,
            Err(error) => return self.fail(RxError::Receive(ReceiveError::Frame(error))),
        };
        if frame.flags().format != self.cts.flags().format {
            return self.fail(RxError::FormatMismatch);
        }
        let first = matches!(pci, Pci::First { .. });
        let remaining = match (self.phase, pci) {
            (Phase::Ready, Pci::Single(_) | Pci::First { .. }) => None,
            (Phase::Consecutive { remaining, .. }, Pci::Consecutive { .. }) => remaining,
            (Phase::Flow { .. }, Pci::Consecutive { .. }) => {
                return self.fail(RxError::BeforeFlowConfirmation);
            }
            (Phase::Ready, Pci::Consecutive { .. }) => {
                return self.fail(RxError::Receive(ReceiveError::UnexpectedConsecutive));
            }
            _ => return self.fail(RxError::UnexpectedStart),
        };
        // The passive receiver validates the sequence, length and capacity
        // before exposing a payload. Its error paths discard partial state.
        match self.receiver.push(frame) {
            Ok(Outcome::Complete { data, .. }) => {
                self.phase = Phase::Complete;
                Ok(RxEvent::Complete(data))
            }
            Ok(Outcome::InProgress { progress, .. }) => {
                let remaining = remaining.map(|left| left - 1);
                self.phase = if first || remaining == Some(0) {
                    Phase::Flow {
                        since: now,
                        proposed: false,
                        overflow: None,
                    }
                } else {
                    Phase::Consecutive {
                        since: now,
                        remaining,
                    }
                };
                Ok(RxEvent::InProgress(progress))
            }
            Err(
                error @ ReceiveError::Capacity {
                    required,
                    available,
                },
            ) if first => {
                self.phase = Phase::Flow {
                    since: now,
                    proposed: false,
                    overflow: Some(error),
                };
                Ok(RxEvent::OverflowRequired {
                    required,
                    available,
                })
            }
            Err(error) => {
                let error = RxError::Receive(error);
                self.phase = Phase::Failed(error);
                Err(error)
            }
            Ok(Outcome::Ignored | Outcome::FlowControl(_)) => Ok(RxEvent::Ignored),
        }
    }
}
