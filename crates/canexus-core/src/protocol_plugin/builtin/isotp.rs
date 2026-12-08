//! Trusted, statically linked ISO-TP protocol plugin.
//!
//! The registry owns transfer storage; the application owns routing epochs,
//! clocks, authorization, hardware queues and actual transmission.

use std::time::Duration;

use crate::{
    can::{
        isotp::{
            receive::{FlowPoll, ReceiveTransfer, RxConfig, RxError, RxEvent, RxStatus},
            transmit::{Poll, SendTransfer, Status as TxStatus, TxConfig, TxError},
            Addressing, Outcome, Progress, Reassembler, ReceiveError,
        },
        CanFrame, CanId,
    },
    event::{ChannelId, EventDirection, Observed},
    protocol_plugin::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION},
    SourceId,
};

/// Hard per-instance payload ceiling for the built-in plugin, not a wire limit.
pub const MAX_PAYLOAD: usize = 1024 * 1024;

/// One explicitly routed observation stream in the owner's capture epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    pub source: SourceId,
    pub channel: ChannelId,
    pub direction: EventDirection,
}

impl Route {
    fn matches(self, event: &Observed<CanFrame>) -> bool {
        event.id.source == self.source
            && event.channel == self.channel
            && event.direction == self.direction
    }
}

/// Initial state of one passive stream or one active transfer.
pub enum Mode {
    Passive {
        id: CanId,
        addressing: Addressing,
        capacity: usize,
    },
    Receive {
        config: RxConfig,
        capacity: usize,
        now: Duration,
    },
    Transmit {
        config: TxConfig,
        payload: Box<[u8]>,
        now: Duration,
    },
}

/// Explicit configuration; no hardware handle or authorization is accepted.
pub struct Config {
    pub route: Route,
    pub mode: Mode,
}

/// Plugin setup and operation errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidCapacity,
    AllocationFailed,
    Passive(ReceiveError),
    Receive(RxError),
    Transmit(TxError),
    WrongMode,
}

/// ISO-TP observation result, borrowing completed payloads from the instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation<'a> {
    Ignored,
    Passive(Outcome<'a>),
    Receive(RxEvent<'a>),
    FlowControl(bool),
}

/// Transfer status without advancing the owner-supplied clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Passive(Option<Progress>),
    Receive(RxStatus),
    Transmit(TxStatus),
}

/// A proposal is not permission to transmit. Indexes are instance-local.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Pending,
    Frame { index: u32, frame: CanFrame },
    Complete,
}

impl From<FlowPoll> for Action {
    fn from(poll: FlowPoll) -> Self {
        match poll {
            FlowPoll::Pending => Self::Pending,
            FlowPoll::Frame { index, frame } => Self::Frame { index, frame },
            FlowPoll::Complete => Self::Complete,
        }
    }
}

impl From<Poll> for Action {
    fn from(poll: Poll) -> Self {
        match poll {
            Poll::Pending => Self::Pending,
            Poll::Frame { index, frame } => Self::Frame { index, frame },
            Poll::Complete => Self::Complete,
        }
    }
}

enum State {
    Passive(Reassembler<Vec<u8>>),
    Receive(Box<ReceiveTransfer<Vec<u8>>>),
    Transmit(SendTransfer<Box<[u8]>>),
}

/// One independent ISO-TP stream/transfer owned by the protocol registry.
///
/// The owner must close active instances after cancelling/draining queued
/// hardware work. Never reuse confirmations across handles or capture epochs.
/// The passive instance can receive successive messages; active instances
/// are single-transfer state machines.
pub struct Instance {
    route: Route,
    state: State,
}

impl Instance {
    /// Returns the configured route.
    #[must_use]
    pub const fn route(&self) -> Route {
        self.route
    }

    /// Processes an observation only on the configured source/channel/direction.
    ///
    /// The caller supplies monotonic scheduler time, not raw bus ticks.
    /// The owner must notify capture gaps and close on epoch changes.
    pub fn observe(
        &mut self,
        event: &Observed<CanFrame>,
        now: Duration,
    ) -> Result<Observation<'_>, Error> {
        if !self.route.matches(event) {
            return Ok(Observation::Ignored);
        }
        match &mut self.state {
            State::Passive(receiver) => receiver
                .push(&event.value)
                .map(Observation::Passive)
                .map_err(Error::Passive),
            State::Receive(receiver) => receiver
                .on_frame(&event.value, now)
                .map(Observation::Receive)
                .map_err(Error::Receive),
            State::Transmit(sender) => sender
                .on_flow_control(&event.value, now)
                .map(Observation::FlowControl)
                .map_err(Error::Transmit),
        }
    }

    /// Returns the state without advancing time or proposing a frame.
    #[must_use]
    pub fn status(&self) -> Status {
        match &self.state {
            State::Passive(receiver) => Status::Passive(receiver.progress()),
            State::Receive(receiver) => Status::Receive(receiver.status()),
            State::Transmit(sender) => Status::Transmit(sender.status()),
        }
    }

    /// Advances active timeouts and proposes at most one frame.
    ///
    /// The owner must apply the central authorization and scheduler admission
    /// gates before any actual transmission. Passive instances cannot poll TX.
    pub fn poll(&mut self, now: Duration) -> Result<Action, Error> {
        match &mut self.state {
            State::Passive(_) => Err(Error::WrongMode),
            State::Receive(receiver) => receiver
                .poll_flow(now)
                .map(Action::from)
                .map_err(Error::Receive),
            State::Transmit(sender) => sender.poll(now).map(Action::from).map_err(Error::Transmit),
        }
    }

    /// Confirms actual successful bus transmission, never mere queue admission.
    pub fn confirm_sent(&mut self, index: u32, now: Duration) -> Result<(), Error> {
        match &mut self.state {
            State::Passive(_) => Err(Error::WrongMode),
            State::Receive(receiver) => receiver.confirm_flow(index, now).map_err(Error::Receive),
            State::Transmit(sender) => sender.confirm_sent(index, now).map_err(Error::Transmit),
        }
    }

    /// Invalidates incomplete data on a capture gap.
    ///
    /// The owner must separately withdraw pending hardware work. Passive
    /// monitoring can resume with the next start frame; active transfers stop.
    pub fn abort_gap(&mut self) -> Option<Progress> {
        match &mut self.state {
            State::Passive(receiver) => receiver.reset(),
            State::Receive(receiver) => receiver.abort_gap(),
            State::Transmit(sender) => {
                sender.cancel();
                None
            }
        }
    }

    /// Stops active proposals or discards incomplete passive data.
    ///
    /// The owner must separately withdraw pending hardware work.
    pub fn cancel(&mut self) {
        match &mut self.state {
            State::Passive(receiver) => {
                receiver.reset();
            }
            State::Receive(receiver) => receiver.cancel(),
            State::Transmit(sender) => sender.cancel(),
        }
    }
}

fn buffer(capacity: usize) -> Result<Vec<u8>, Error> {
    if !(1..=MAX_PAYLOAD).contains(&capacity) {
        return Err(Error::InvalidCapacity);
    }
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|_| Error::AllocationFailed)?;
    buffer.resize(capacity, 0);
    Ok(buffer)
}

/// Standalone ISO-TP factory, independent of UDS and GUI code.
pub struct Isotp;

impl ProtocolPlugin for Isotp {
    const MANIFEST: Manifest = Manifest {
        id: "org.canexus.isotp",
        version: [0, 1, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::CanObservation,
        request_planning: true,
    };
    type Config = Config;
    type Instance = Instance;
    type Error = Error;

    fn create(config: Config) -> Result<Instance, Error> {
        let state = match config.mode {
            Mode::Passive {
                id,
                addressing,
                capacity,
            } => State::Passive(Reassembler::new(id, addressing, buffer(capacity)?)),
            Mode::Receive {
                config,
                capacity,
                now,
            } => State::Receive(Box::new(
                ReceiveTransfer::new(config, buffer(capacity)?, now).map_err(Error::Receive)?,
            )),
            Mode::Transmit {
                config,
                payload,
                now,
            } => {
                if config.max_payload > MAX_PAYLOAD || payload.len() > MAX_PAYLOAD {
                    return Err(Error::InvalidCapacity);
                }
                State::Transmit(SendTransfer::new(config, payload, now).map_err(Error::Transmit)?)
            }
        };
        Ok(Instance {
            route: config.route,
            state,
        })
    }
}
