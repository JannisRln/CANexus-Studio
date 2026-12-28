//! State changes, emergencies and SDO transfers of CANopen nodes, for
//! listeners that must not mistake another bus for CANopen.
//!
//! Emergencies use ordinary 11-bit identifiers. A channel therefore reports
//! only after [`Networks`] recognized it; what it showed before is held back
//! and then reported first, with its own times.

use super::transactions::{self, Open, Transfer};
use crate::{
    canopen::{self, sdo, Emergency, Heartbeat, Message, NodeId},
    observer::Networks,
};
use canexus_core::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed},
    time::EventTimestamp,
    SourceId,
};
use std::collections::{HashMap, VecDeque};

/// Most channels followed in one capture.
const MAX_CHANNELS: usize = 64;
/// Changes held back per channel before it is recognized; the oldest go first.
const MAX_WAITING: usize = 64;

/// What a node reported.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Report {
    /// The node booted or its heartbeat shows another state than before.
    State {
        /// State of the heartbeat before; `None` for the first one.
        old: Option<Heartbeat>,
        /// State of this heartbeat.
        new: Heartbeat,
    },
    /// An emergency message, also the one that ends an error.
    Emergency(Emergency),
    /// A transfer through the default SDO connection of the node is over.
    Transfer(Transfer),
}

/// A report with the frame it came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    /// Channel of the frame.
    pub channel: ChannelId,
    /// Whether the frame was received or sent by this application.
    pub direction: EventDirection,
    /// Time of the frame.
    pub timestamp: EventTimestamp,
    /// Node that reported.
    pub node: NodeId,
    /// What it reported.
    pub report: Report,
}

#[derive(Debug, Default)]
struct Channel {
    recognized: bool,
    states: HashMap<NodeId, Heartbeat>,
    transfers: HashMap<NodeId, Option<Open>>,
    waiting: VecDeque<Change>,
}

/// Finds the changes in the ordered frames of one capture.
#[derive(Debug, Default)]
pub struct Changes {
    channels: HashMap<(SourceId, ChannelId), Channel>,
    /// Last sequence of each source.
    previous: HashMap<SourceId, u64>,
}

impl Changes {
    /// Consumes ordered frames after `networks` saw them.
    pub fn observe(
        &mut self,
        networks: &Networks,
        events: &[Observed<CanFrame>],
        mut listener: impl FnMut(Change),
    ) {
        // `networks` already knows this batch, so one look per channel is
        // enough and nothing overtakes what was held back.
        for (key, channel) in &mut self.channels {
            if !channel.recognized && networks.contains(*key) {
                channel.recognized = true;
                channel.waiting.drain(..).for_each(&mut listener);
            }
        }
        for event in events {
            let sequence = event.id.sequence;
            let previous = self.previous.insert(event.id.source, sequence);
            if previous.is_some_and(|last| last.checked_add(1) != Some(sequence)) {
                // Frames are missing, maybe parts of the transfers.
                for ((source, _), channel) in &mut self.channels {
                    if *source == event.id.source {
                        channel.transfers.clear();
                    }
                }
            }
            let id = event.value.id();
            if id.is_extended()
                || !matches!(id.raw(), 0x081..=0x0ff | 0x581..=0x5ff | 0x601..=0x67f | 0x701..=0x77f)
            {
                continue;
            }
            let endpoint = sdo::endpoint(&event.value);
            let message = canopen::decode(&event.value).ok().flatten();
            if endpoint.is_none() && message.is_none() {
                continue;
            }
            let key = (event.id.source, event.channel);
            if !self.channels.contains_key(&key) && self.channels.len() >= MAX_CHANNELS {
                continue;
            }
            let channel = self.channels.entry(key).or_insert_with(|| Channel {
                recognized: networks.contains(key),
                ..Channel::default()
            });
            let (node, report) = match message {
                None => {
                    let Some((node, side)) = endpoint else {
                        continue;
                    };
                    let open = channel.transfers.entry(node).or_default();
                    match transactions::observe(open, event, side) {
                        Some(transfer) => (node, Report::Transfer(transfer)),
                        None => continue,
                    }
                }
                Some(Message::Heartbeat(node, new)) => {
                    let old = channel.states.insert(node, new);
                    if old == Some(new) && new != Heartbeat::BootUp {
                        continue;
                    }
                    (node, Report::State { old, new })
                }
                Some(Message::Emergency(node, emergency)) => (node, Report::Emergency(emergency)),
                Some(Message::Nmt(..)) => continue,
            };
            let change = Change {
                channel: event.channel,
                direction: event.direction,
                timestamp: event.timestamp,
                node,
                report,
            };
            if channel.recognized {
                listener(change);
            } else {
                if channel.waiting.len() == MAX_WAITING {
                    channel.waiting.pop_front();
                }
                channel.waiting.push_back(change);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::Recognizer;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::RawEventId,
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    };

    /// Observes batches of (channel, identifier, data) and lists the changes
    /// after each as (channel, node, time, report).
    fn changes(batches: &[&[(u32, u16, &[u8])]]) -> Vec<Vec<(u32, u8, u64, Report)>> {
        let networks = Networks::default();
        let mut recognizer = Recognizer::default();
        let mut changes = Changes::default();
        let mut sequence = 0;
        batches
            .iter()
            .map(|batch| {
                let events: Vec<_> = batch
                    .iter()
                    .map(|(channel, id, data)| {
                        sequence += 1;
                        Observed {
                            id: RawEventId {
                                source: SourceId::new(1),
                                sequence,
                            },
                            channel: ChannelId::new(*channel),
                            timestamp: EventTimestamp::new(
                                sequence,
                                ClockDomainId::new(1),
                                TimestampResolution::new(1_000_000, 1).unwrap(),
                                TimestampOrigin::Hardware,
                                TimestampQuality::Uncorrelated,
                            ),
                            direction: EventDirection::Rx,
                            value: CanFrame::new(
                                CanId::standard(*id).unwrap(),
                                CanFrameFlags::CLASSIC,
                                data.len() as u8,
                                data,
                            )
                            .unwrap(),
                        }
                    })
                    .collect();
                recognizer.observe(&networks, &events);
                let mut seen = Vec::new();
                changes.observe(&networks, &events, |change| {
                    seen.push((
                        change.channel.get(),
                        change.node.get(),
                        change.timestamp.ticks,
                        change.report,
                    ));
                });
                seen
            })
            .collect()
    }

    const FAULT: &[u8] = &[0x10, 0x42, 9, 1, 2, 3, 4, 5];

    fn fault() -> Report {
        Report::Emergency(Emergency {
            code: 0x4210,
            register: 9,
            manufacturer: [1, 2, 3, 4, 5],
        })
    }

    fn state(old: Option<Heartbeat>, new: Heartbeat) -> Report {
        Report::State { old, new }
    }

    #[test]
    fn a_state_is_reported_once_and_a_boot_up_always() {
        use Heartbeat::{BootUp, Operational, PreOperational, Stopped};
        let seen = changes(&[
            &[(1, 0x705, &[0]), (1, 0x085, FAULT)],
            // Held back until this heartbeat proves CANopen.
            &[(1, 0x705, &[127]), (1, 0x705, &[127]), (1, 0x705, &[5])],
            &[(1, 0x705, &[5]), (1, 0x706, &[4]), (1, 0x000, &[1, 0])],
            &[(1, 0x705, &[0]), (1, 0x705, &[0]), (1, 0x085, FAULT)],
        ]);
        assert_eq!(
            seen,
            [
                vec![],
                vec![
                    (1, 5, 1, state(None, BootUp)),
                    (1, 5, 2, fault()),
                    (1, 5, 3, state(Some(BootUp), PreOperational)),
                    (1, 5, 5, state(Some(PreOperational), Operational)),
                ],
                vec![(1, 6, 7, state(None, Stopped))],
                vec![
                    (1, 5, 9, state(Some(Operational), BootUp)),
                    (1, 5, 10, state(Some(BootUp), BootUp)),
                    (1, 5, 11, fault()),
                ],
            ]
        );
    }

    #[test]
    fn another_bus_reports_nothing_and_an_sdo_answer_releases_what_waits() {
        let noise: Vec<(u32, u16, &[u8])> = vec![(2, 0x090, FAULT); MAX_WAITING + 5];
        let seen = changes(&[
            &noise,
            &[(1, 0x085, FAULT)],
            &[
                (1, 0x605, &[0x40, 0x18, 0x10, 1, 0, 0, 0, 0]),
                (1, 0x585, &[0x43, 0x18, 0x10, 1, 0x4f, 1, 0, 0]),
            ],
            &[(2, 0x705, &[5]), (2, 0x705, &[5])],
        ]);
        assert!(seen[0].is_empty() && seen[1].is_empty());
        let start = noise.len() as u64;
        assert_eq!(seen[2][0], (1, 5, start + 1, fault()));
        let (1, 5, time, Report::Transfer(transfer)) = &seen[2][1] else {
            panic!("no transfer: {:?}", seen[2]);
        };
        assert_eq!((*time, transfer.object.index), (start + 3, 0x1018));
        assert_eq!(seen[2].len(), 2);
        // Only the newest were held back.
        assert_eq!(seen[3].len(), MAX_WAITING + 1);
        assert_eq!(seen[3][0], (2, 0x10, 6, fault()));
    }
}
