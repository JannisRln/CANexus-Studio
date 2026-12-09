//! Bounded, source- and channel-scoped raw diagnostic observation history.
//!
//! Retention eviction is distinct from capture loss. Observed frames are not
//! transaction results, device identity, or proof of applied configuration.

use crate::canopen::{self, sdo, NodeId};
use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, Observed},
    SourceId,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};

/// Maximum retained EMCY observations per channel.
pub const EMCY_CAPACITY: usize = 128;
/// Maximum retained default SDO observations per channel.
pub const SDO_CAPACITY: usize = 512;

/// Kind of diagnostic candidate under the predefined connection set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Emergency frame, including malformed candidates.
    Emergency,
    /// Default SDO client/server frame, including malformed candidates.
    Sdo,
}

/// Original observation, not an inferred device state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    /// Original capture envelope and frame.
    pub event: Observed<CanFrame>,
    /// Delivery time on the host's monotonic measurement timeline.
    pub observed_at: Duration,
    /// Candidate node from the predefined identifier.
    pub node: NodeId,
    /// Diagnostic candidate kind.
    pub kind: Kind,
}

impl Entry {
    /// Decode the retained frame without interpreting it as a transaction.
    #[must_use]
    pub fn detail(&self) -> String {
        match self.kind {
            Kind::Emergency => match canopen::decode(&self.event.value) {
                Ok(Some(canopen::Message::Emergency(_, emcy))) => format!(
                    "0x{:04X} · register 0x{:02X} · manufacturer {:02X?}{}",
                    emcy.code,
                    emcy.register,
                    emcy.manufacturer,
                    if emcy.code == 0 {
                        " · error reset"
                    } else {
                        ""
                    }
                ),
                Err(error) => format!("Invalid EMCY: {error:?}"),
                _ => "Not an EMCY frame".into(),
            },
            Kind::Sdo => match sdo::decode(&self.event.value) {
                Ok(Some(frame)) => match frame.message {
                    sdo::Message::Abort(object, code) => format!(
                        "{:?} abort {:04X}:{:02X} 0x{code:08X}: {}",
                        frame.side,
                        object.index,
                        object.subindex,
                        sdo::abort_description(code).unwrap_or("Unknown abort code")
                    ),
                    message => format!("{:?} {message:?}", frame.side),
                },
                Err(error) => format!("Invalid SDO: {error:?}"),
                Ok(None) => "Not a default SDO frame".into(),
            },
        }
    }

    /// Includes raw malformed diagnostic candidates and decoded SDO aborts.
    #[must_use]
    pub fn is_error(&self) -> bool {
        match self.kind {
            Kind::Emergency => match canopen::decode(&self.event.value) {
                Ok(Some(canopen::Message::Emergency(_, emcy))) => emcy.code != 0,
                _ => true,
            },
            Kind::Sdo => match sdo::decode(&self.event.value) {
                Ok(Some(frame)) => matches!(frame.message, sdo::Message::Abort(..)),
                _ => true,
            },
        }
    }
}

/// Immutable diagnostic history, oldest delivery first. Shared across views.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Retained EMCY candidates.
    pub emergency: Arc<[Entry]>,
    /// Retained default SDO candidates.
    pub sdo: Arc<[Entry]>,
    /// EMCY observations evicted by the local retention limit.
    pub emergency_evicted: u64,
    /// SDO observations evicted by the local retention limit.
    pub sdo_evicted: u64,
}

struct Ring {
    entries: VecDeque<Entry>,
    limit: usize,
    evicted: u64,
    published: Arc<[Entry]>,
    dirty: bool,
}

impl Ring {
    fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(limit),
            limit,
            evicted: 0,
            published: Arc::default(),
            dirty: false,
        }
    }

    fn push(&mut self, entry: Entry) {
        if self.entries.len() == self.limit {
            self.entries.pop_front();
            self.evicted = self.evicted.saturating_add(1);
        }
        self.entries.push_back(entry);
        self.dirty = true;
    }

    fn snapshot(&mut self) -> Arc<[Entry]> {
        if self.dirty {
            self.published = self.entries.iter().copied().collect();
            self.dirty = false;
        }
        Arc::clone(&self.published)
    }
}

/// Independent bounded rings prevent SDO traffic from evicting EMCY reports.
/// The host creates a new history for each capture epoch and logical channel.
pub struct History {
    source: SourceId,
    channel: ChannelId,
    emergency: Ring,
    sdo: Ring,
}

impl History {
    /// Allocate all mutable retention storage before frame delivery.
    #[must_use]
    pub fn new(source: SourceId, channel: ChannelId) -> Self {
        Self {
            source,
            channel,
            emergency: Ring::new(EMCY_CAPACITY),
            sdo: Ring::new(SDO_CAPACITY),
        }
    }

    /// Retain only standard Classic CAN diagnostic candidates on this route.
    /// No allocation on the observation path; malformed payloads stay visible.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let frame = &event.value;
        if event.id.source != self.source
            || event.channel != self.channel
            || frame.id().is_extended()
            || frame.flags().format != CanFormat::Classic
            || frame.flags().remote
        {
            return;
        }
        let raw = frame.id().raw();
        let kind = match raw {
            0x081..=0x0ff => Kind::Emergency,
            0x581..=0x5ff | 0x601..=0x67f => Kind::Sdo,
            _ => return,
        };
        let node = NodeId::new((raw & 0x7f) as u8).expect("nonzero node in matched range");
        let entry = Entry {
            event: *event,
            observed_at: now,
            node,
            kind,
        };
        match kind {
            Kind::Emergency => self.emergency.push(entry),
            Kind::Sdo => self.sdo.push(entry),
        }
    }

    /// Publish at the host's snapshot cadence; unchanged rings reuse their Arc.
    pub fn snapshot(&mut self) -> Snapshot {
        Snapshot {
            emergency: self.emergency.snapshot(),
            sdo: self.sdo.snapshot(),
            emergency_evicted: self.emergency.evicted,
            sdo_evicted: self.sdo.evicted,
        }
    }
}
