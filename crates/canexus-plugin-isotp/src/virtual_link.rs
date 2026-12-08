//! Deterministic, in-memory transport using the registered ISO-TP plugin.
//!
//! This is an application-side virtual bus fixture, not a physical driver.
//! It owns a private registry and cannot submit work to a hardware scheduler.
//! The caller supplies virtual time and observes frames and response starts.

use std::time::Duration;

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::{Error as HostError, OpenError, Registry, CONTRACT_VERSION},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

use crate::{
    decode,
    plugin::{Action, Config, Error as PluginError, Isotp, Mode, Observation, Route, MAX_PAYLOAD},
    receive::{RxConfig, RxEvent},
    transmit::TxConfig,
    Pci,
};

/// Direction relative to the virtual message sender, not a real CAN adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameKind {
    Data,
    FlowControl,
}

/// Observations produced by the deterministic virtual transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<'a> {
    Frame {
        kind: FrameKind,
        frame: &'a CanFrame,
        at: Duration,
    },
    /// A valid first frame started a segmented message.
    FirstFrame {
        data: &'a [u8],
        at: Duration,
    },
}

/// Explicit virtual transport limits and endpoint configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Link {
    pub tx: TxConfig,
    pub rx: RxConfig,
    pub receive_capacity: usize,
    /// Virtual time advanced per loop iteration, not per physical frame.
    pub step: Duration,
    pub max_steps: u32,
}

/// Failure to complete a virtual transfer; observer failures retain their type.
#[derive(Debug, Eq, PartialEq)]
pub enum Error<E> {
    InvalidLimits,
    AllocationFailed,
    ClockOverflow,
    Registry(HostError),
    Open(OpenError<PluginError>),
    Protocol(PluginError),
    UnexpectedObservation,
    StepLimit,
    Observer(E),
}

fn observation(
    route: Route,
    sequence: u64,
    now: Duration,
    frame: CanFrame,
) -> Option<Observed<CanFrame>> {
    Some(Observed {
        id: RawEventId {
            source: route.source,
            sequence,
        },
        channel: route.channel,
        timestamp: EventTimestamp::new(
            u64::try_from(now.as_nanos()).ok()?,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1)?,
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: route.direction,
        value: frame,
    })
}

impl Link {
    /// Transfers one complete application message through two independent
    /// registered ISO-TP instances. No hardware or permission grant is used.
    ///
    /// The callback receives actual simulated frames in order, and a typed
    /// first-frame payload notification before message completion. Callback
    /// errors abort the isolated transfer. Timing matches the existing
    /// deterministic virtual diagnostics loop.
    pub fn transfer<E>(
        self,
        payload: &[u8],
        mut now: Duration,
        mut observe: impl FnMut(Event<'_>) -> Result<(), E>,
    ) -> Result<(Vec<u8>, Duration), Error<E>> {
        if self.step.is_zero()
            || self.max_steps == 0
            || !(1..=MAX_PAYLOAD).contains(&self.receive_capacity)
            || self.tx.max_payload > MAX_PAYLOAD
            || payload.len() > self.tx.max_payload
        {
            return Err(Error::InvalidLimits);
        }

        // Own the message once at the plugin boundary; no per-frame allocation.
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(payload.len())
            .map_err(|_| Error::AllocationFailed)?;
        owned.extend_from_slice(payload);

        let data_route = Route {
            source: SourceId::new(1),
            channel: ChannelId::new(1),
            direction: EventDirection::Tx,
        };
        let flow_route = Route {
            direction: EventDirection::Rx,
            ..data_route
        };
        let mut registry = Registry::new(1, 2);
        registry.register::<Isotp>().map_err(Error::Registry)?;
        let tx = registry
            .open::<Isotp>(
                CONTRACT_VERSION,
                Config {
                    route: flow_route,
                    mode: Mode::Transmit {
                        config: self.tx,
                        payload: owned.into_boxed_slice(),
                        now,
                    },
                },
            )
            .map_err(Error::Open)?;
        let rx = registry
            .open::<Isotp>(
                CONTRACT_VERSION,
                Config {
                    route: data_route,
                    mode: Mode::Receive {
                        config: self.rx,
                        capacity: self.receive_capacity,
                        now,
                    },
                },
            )
            .map_err(Error::Open)?;
        let mut sequence = 0u64;
        for _ in 0..self.max_steps {
            now = now.checked_add(self.step).ok_or(Error::ClockOverflow)?;
            let sender = registry.get_mut::<Isotp>(tx).map_err(Error::Registry)?;
            if let Action::Frame { index, frame } = sender.poll(now).map_err(Error::Protocol)? {
                sequence += 1;
                let event = observation(data_route, sequence, now, frame)
                    .ok_or(Error::ClockOverflow)?;
                observe(Event::Frame {
                    kind: FrameKind::Data,
                    frame: &frame,
                    at: now,
                })
                .map_err(Error::Observer)?;
                // Virtual transmission is instantaneous at the supplied time.
                sender.confirm_sent(index, now).map_err(Error::Protocol)?;
                let receiver = registry.get_mut::<Isotp>(rx).map_err(Error::Registry)?;
                match receiver.observe(&event, now).map_err(Error::Protocol)? {
                    Observation::Receive(RxEvent::Complete(data)) => {
                        return Ok((data.to_vec(), now));
                    }
                    Observation::Receive(RxEvent::InProgress(_)) => {
                        if let Ok(Pci::First { data, .. }) =
                            decode(&frame, self.rx.data_addressing)
                        {
                            observe(Event::FirstFrame { data, at: now })
                                .map_err(Error::Observer)?;
                        }
                    }
                    Observation::Receive(RxEvent::OverflowRequired { .. }) => {}
                    _ => return Err(Error::UnexpectedObservation),
                }
            }

            let receiver = registry.get_mut::<Isotp>(rx).map_err(Error::Registry)?;
            if let Action::Frame { index, frame } = receiver.poll(now).map_err(Error::Protocol)? {
                sequence += 1;
                let event = observation(flow_route, sequence, now, frame)
                    .ok_or(Error::ClockOverflow)?;
                observe(Event::Frame {
                    kind: FrameKind::FlowControl,
                    frame: &frame,
                    at: now,
                })
                .map_err(Error::Observer)?;
                receiver.confirm_sent(index, now).map_err(Error::Protocol)?;
                let sender = registry.get_mut::<Isotp>(tx).map_err(Error::Registry)?;
                if sender.observe(&event, now).map_err(Error::Protocol)?
                    != Observation::FlowControl(true)
                {
                    return Err(Error::UnexpectedObservation);
                }
            }
        }
        Err(Error::StepLimit)
    }
}
