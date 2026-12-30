//! Frames that belong together, for filters that keep whole messages
//! (REQ-TRACE-052).
//!
//! A filter looks at one frame at a time, so it cuts a message of several
//! frames, or a diagnostic answer from its request. With "Related frames" a
//! search first collects the messages and exchanges a direct match belongs
//! to, and then also lists their other frames.

use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    sync::Arc,
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed, RawEventId},
};
use canexus_plugin_canopen::observer::{sdo_connection, SdoConnection};
use canexus_plugin_uds::Exchange;

use crate::{
    j1939_transport::{Transfer, TransferLog},
    xcp_names::Route,
};

type Key = (RawEventId, ChannelId);

fn key(event: &Observed<CanFrame>) -> Key {
    (event.id, event.channel)
}

/// Frames that arrived as one unit: a J1939 message of several frames, a
/// diagnostic request with its answer or an XCP command with its answers.
enum Group {
    Transfer(Arc<Transfer>),
    Exchange(Arc<Exchange>),
    Dialog(ChannelId, Vec<RawEventId>),
}

impl Group {
    fn each_frame(&self, mut take: impl FnMut(Key)) {
        match self {
            Self::Transfer(transfer) => transfer.frames().for_each(take),
            Self::Exchange(exchange) => {
                for id in &exchange.frames {
                    take((*id, exchange.route.channel));
                }
            }
            Self::Dialog(channel, frames) => {
                for id in frames {
                    take((*id, *channel));
                }
            }
        }
    }
}

/// Accesses to the objects of CANopen nodes. An access has all SDO frames of
/// its node between two sequences.
#[derive(Default)]
struct Accesses(HashMap<SdoConnection, Vec<Access>>);

struct Access {
    first: u64,
    last: u64,
    found: bool,
}

impl Accesses {
    /// The connection of `event` and the place of its access there.
    fn place(&self, event: &Observed<CanFrame>) -> Option<(SdoConnection, usize)> {
        if self.0.is_empty() {
            return None;
        }
        let connection = sdo_connection(event)?;
        let accesses = self.0.get(&connection)?;
        let sequence = event.id.sequence;
        let place = accesses.partition_point(|access| access.first <= sequence);
        let place = place.checked_sub(1)?;
        (sequence <= accesses[place].last).then_some((connection, place))
    }

    fn found(&self, event: &Observed<CanFrame>) -> Option<bool> {
        let (connection, place) = self.place(event)?;
        Some(self.0.get(&connection)?[place].found)
    }

    fn note(&mut self, event: &Observed<CanFrame>) {
        let place = self.place(event);
        if let Some((accesses, place)) =
            place.and_then(|(connection, place)| Some((self.0.get_mut(&connection)?, place)))
        {
            accesses[place].found = true;
        }
    }
}

/// Collects the groups with a direct match. It works on the groups known at
/// the start, so the first and the second pass of a search agree.
pub(crate) struct Collector {
    groups: Vec<Group>,
    /// One group of each frame.
    index: HashMap<Key, u32>,
    /// Further groups: one request to all ECUs belongs to every answer.
    shared: HashMap<Key, Vec<u32>>,
    found: Vec<bool>,
    accesses: Accesses,
}

impl Collector {
    /// `xcp` are the ECUs of the project; other frames can look like XCP.
    pub(crate) fn new(log: &TransferLog, xcp: &[Route]) -> Self {
        // Only references are copied while the capture worker may wait.
        let transfers = log.transfers().into_iter().map(Group::Transfer);
        let exchanges = log.uds.exchanges().into_iter().map(Group::Exchange);
        let dialogs = log.xcp.dialogs(xcp).into_iter();
        let dialogs = dialogs.map(|(channel, frames)| Group::Dialog(channel, frames));
        let groups: Vec<_> = transfers.chain(exchanges).chain(dialogs).collect();
        let access = |(first, last)| Access {
            first,
            last,
            found: false,
        };
        let accesses = log.canopen.sdo_accesses().into_iter();
        let accesses = accesses
            .map(|(connection, ranges)| (connection, ranges.into_iter().map(access).collect()));
        let mut index = HashMap::new();
        let mut shared: HashMap<Key, Vec<u32>> = HashMap::new();
        for (at, group) in groups.iter().enumerate() {
            let at = u32::try_from(at).unwrap_or(u32::MAX);
            group.each_frame(|key| match index.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(at);
                }
                Entry::Occupied(slot) if *slot.get() == at => {}
                Entry::Occupied(_) => shared.entry(key).or_default().push(at),
            });
        }
        Self {
            found: vec![false; groups.len()],
            groups,
            index,
            shared,
            accesses: Accesses(accesses.collect()),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.accesses.0.is_empty()
    }

    /// Notes `event` if it belongs to a group that is not kept yet and
    /// `matches`, which is asked only then.
    pub(crate) fn note(&mut self, event: &Observed<CanFrame>, matches: impl FnOnce() -> bool) {
        let key = key(event);
        let Some(&first) = self.index.get(&key) else {
            if self.accesses.found(event) == Some(false) && matches() {
                self.accesses.note(event);
            }
            return;
        };
        let groups = || std::iter::once(&first).chain(self.shared.get(&key).into_iter().flatten());
        if groups().all(|&at| self.found[at as usize]) || !matches() {
            return;
        }
        for at in groups().copied().collect::<Vec<_>>() {
            self.found[at as usize] = true;
        }
    }

    pub(crate) fn finish(mut self) -> Related {
        let mut frames = HashSet::new();
        for (group, _) in self
            .groups
            .iter()
            .zip(self.found)
            .filter(|(_, found)| *found)
        {
            group.each_frame(|key| {
                frames.insert(key);
            });
        }
        let accesses = &mut self.accesses.0;
        for accesses in accesses.values_mut() {
            accesses.retain(|access| access.found);
        }
        accesses.retain(|_, accesses| !accesses.is_empty());
        Related {
            frames,
            accesses: self.accesses,
        }
    }
}

/// All frames of the messages and exchanges with a direct match.
#[derive(Default)]
pub(crate) struct Related {
    frames: HashSet<Key>,
    accesses: Accesses,
}

impl Related {
    pub(crate) fn contains(&self, event: &Observed<CanFrame>) -> bool {
        (!self.frames.is_empty() && self.frames.contains(&key(event)))
            || self.accesses.found(event) == Some(true)
    }

    pub(crate) fn bytes(&self) -> usize {
        let accesses = self.accesses.0.values().map(Vec::capacity).sum::<usize>();
        self.frames.capacity() * (size_of::<Key>() + 1) + accesses * size_of::<Access>()
    }
}
