//! XCP CTO framing and exact endpoint routing over CAN Classic/CAN FD.
//!
//! The transport sends one complete CTO per CAN data frame, never ISO-TP.
//! It owns no hardware, timers, queues or routing registry. The host must
//! exclusively reserve the configured route, enforce TX authorization at
//! actual dispatch, and invalidate its XCP session on uncertain delivery.

use crate::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameError, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed},
    transmit::{JobId, TxAuthorization, TxError, TxJobSpec, TxScheduler},
    SourceId,
};
use std::time::Duration;

use super::{Command, Padding, State};

/// Explicit padding policy for outgoing CTO frames. Receive framing always
/// permits trailing link padding; the XCP session checks logical lengths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxPadding {
    /// Select the smallest legal DLC, filling only mandatory FD rounding.
    Minimal { byte: u8 },
    /// Use the configured maximum DLC for every CTO.
    Fixed { byte: u8 },
}

/// A logical CAN endpoint is tied to a source/channel, not just an ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub source: SourceId,
    pub channel: ChannelId,
    pub request_id: CanId,
    pub response_id: CanId,
    pub format: CanFormat,
    pub bit_rate_switch: bool,
    pub max_dlc: u8,
    pub padding: TxPadding,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    IdenticalIds,
    InvalidDlc,
    InvalidFlags,
    InsufficientCapacity,
    RecoveryRequired,
    EmptyPacket,
    PacketTooLarge { actual: usize, maximum: usize },
    UnrepresentableLength { actual: usize, maximum: usize },
    RemoteFrame,
    FormatChanged,
    Frame(CanFrameError),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubmitError {
    Framing(Error),
    Scheduler(TxError),
}

/// Validated transport limits, suitable for constructing a Session or
/// CalibrationSession. The host must use these values, not guess MAX_CTO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub max_cto: u8,
    pub max_dto: u16,
    pub padding: Padding,
}

/// Stateless, allocation-free route/framing adapter. Separate instances
/// can address separate ECUs; route uniqueness is the host's responsibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CanEndpoint {
    config: Config,
    capacity: u8,
}

impl CanEndpoint {
    /// At least eight wire bytes are required for normal XCP CONNECT.
    pub fn new(config: Config) -> Result<Self, Error> {
        if config.request_id == config.response_id {
            return Err(Error::IdenticalIds);
        }
        if config.format == CanFormat::Classic && config.bit_rate_switch {
            return Err(Error::InvalidFlags);
        }
        let capacity = payload_len_from_dlc(config.format, config.max_dlc)
            .ok_or(Error::InvalidDlc)?;
        if capacity < 8 {
            return Err(Error::InsufficientCapacity);
        }
        Ok(Self { config, capacity })
    }

    #[must_use]
    pub const fn config(self) -> Config {
        self.config
    }

    #[must_use]
    pub const fn limits(self) -> Limits {
        Limits {
            max_cto: self.capacity,
            max_dto: self.capacity as u16,
            padding: Padding::AllowTrailing,
        }
    }

    /// Check whether two endpoint routes conflict on the same captured bus.
    /// The caller must additionally reserve the physical route if multiple
    /// capture sources represent the same hardware channel.
    #[must_use]
    pub fn conflicts(self, other: Self) -> bool {
        self.config.source == other.config.source
            && self.config.channel == other.config.channel
            && (self.config.request_id == other.config.request_id
                || self.config.request_id == other.config.response_id
                || self.config.response_id == other.config.request_id
                || self.config.response_id == other.config.response_id)
    }

    fn max_cto(self, state: State) -> Result<usize, Error> {
        match state {
            State::Disconnected => Ok(usize::from(self.capacity)),
            State::Connected(info) => Ok(usize::from(self.capacity.min(info.max_cto))),
            State::RecoveryRequired => Err(Error::RecoveryRequired),
        }
    }

    /// Builds one CTO frame. Padding is explicit; a negotiated CTO limit is
    /// never exceeded even if a CAN FD DLC would round up beyond that limit.
    /// CONNECT uses the configured transport capacity, subsequent commands
    /// use the smaller of negotiated and configured limits.
    pub fn encode(self, command: &Command, state: State) -> Result<CanFrame, Error> {
        let data = command.as_bytes();
        let maximum = self.max_cto(state)?;
        if data.is_empty() {
            return Err(Error::EmptyPacket);
        }
        if data.len() > maximum {
            return Err(Error::PacketTooLarge {
                actual: data.len(),
                maximum,
            });
        }
        let (dlc, fill) = match self.config.padding {
            TxPadding::Minimal { byte } => {
                let dlc = (0..=self.config.max_dlc)
                    .find(|&dlc| {
                        payload_len_from_dlc(self.config.format, dlc)
                            .is_some_and(|len| usize::from(len) >= data.len())
                    })
                    .ok_or(Error::UnrepresentableLength {
                        actual: data.len(),
                        maximum,
                    })?;
                (dlc, byte)
            }
            TxPadding::Fixed { byte } => {
                // A fixed-DLC profile is an explicit wire contract. Do not
                // silently shorten it if an ECU negotiates smaller packets.
                (self.config.max_dlc, byte)
            }
        };
        let len = usize::from(
            payload_len_from_dlc(self.config.format, dlc).ok_or(Error::InvalidDlc)?,
        );
        if len > maximum {
            return Err(Error::UnrepresentableLength {
                actual: len,
                maximum,
            });
        }
        let mut bytes = [fill; 64];
        bytes[..data.len()].copy_from_slice(data);
        let flags = CanFrameFlags {
            format: self.config.format,
            bit_rate_switch: self.config.bit_rate_switch,
            error_state_indicator: false,
            remote: false,
        };
        CanFrame::new(self.config.request_id, flags, dlc, &bytes[..len]).map_err(Error::Frame)
    }

    /// Returns only packets from the exact RX route, preserving full wire
    /// bytes (including any padding and the original PID). Unrelated frames
    /// are ignored without touching session state. A malformed matching
    /// route is an error; the host must invalidate the affected session.
    pub fn receive<'a>(
        self,
        observed: &'a Observed<CanFrame>,
        state: State,
    ) -> Result<Option<&'a [u8]>, Error> {
        if observed.id.source != self.config.source
            || observed.channel != self.config.channel
            || observed.direction != EventDirection::Rx
            || observed.value.id() != self.config.response_id
        {
            return Ok(None);
        }
        let frame = &observed.value;
        if frame.flags().remote {
            return Err(Error::RemoteFrame);
        }
        if frame.flags().format != self.config.format {
            return Err(Error::FormatChanged);
        }
        let packet = frame.data();
        let pid = *packet.first().ok_or(Error::EmptyPacket)?;
        let maximum = match state {
            State::RecoveryRequired => return Err(Error::RecoveryRequired),
            State::Connected(info) if pid <= 0xfb => {
                usize::from(info.max_dto.min(u16::from(self.capacity)))
            }
            _ => self.max_cto(state)?,
        };
        if packet.len() > maximum {
            return Err(Error::PacketTooLarge {
                actual: packet.len(),
                maximum,
            });
        }
        Ok(Some(packet))
    }

    /// Admit a single already prepared CTO through the central TX scheduler.
    /// A returned job ID means admission only, not transmission or response.
    /// The host must track that job/request, enforce live consent before
    /// dispatch, handle cancellation/failure/deadlines and invalidate the
    /// XCP session if admission or delivery fails. No retry is scheduled.
    pub fn submit(
        self,
        command: &Command,
        state: State,
        scheduler: &mut TxScheduler,
        authorization: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, SubmitError> {
        let frame = self.encode(command, state).map_err(SubmitError::Framing)?;
        scheduler
            .start(
                TxJobSpec::OneShot {
                    channel: self.config.channel,
                    frame,
                },
                authorization,
                now,
            )
            .map_err(SubmitError::Scheduler)
    }
}
