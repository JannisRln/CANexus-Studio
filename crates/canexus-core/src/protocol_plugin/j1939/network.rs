//! Bounded inventory of the source addresses seen on one route.
//!
//! An entry says that a frame with this source address was on the bus. It does
//! not say that the ECU is still there, nor which ECU it is: only an address
//! claim names it.

use super::{Header, Name, Provenance, NULL_ADDRESS};
use crate::{can::CanFrame, event::EventDirection, event::Observed};

/// Traffic with one source address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sender {
    /// Frames with this source address, without a limit on their group.
    pub frames: u64,
    pub first: Provenance,
    pub last: Provenance,
    /// Another node sent at least one of the frames. Otherwise all are own
    /// transmissions.
    pub received: bool,
}

/// An ECU that gave up an address it had claimed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Departure {
    pub name: Name,
    /// The address it claimed instead; `None` if it cannot claim one.
    pub moved_to: Option<u8>,
    pub observation: Provenance,
}

/// One slot per legal source address, so the size does not grow with time.
pub(super) struct Senders(Box<[Option<Sender>; NULL_ADDRESS as usize]>);

impl Default for Senders {
    fn default() -> Self {
        Self(Box::new([None; NULL_ADDRESS as usize]))
    }
}

impl Senders {
    pub(super) fn get(&self, address: u8) -> Option<Sender> {
        self.0.get(usize::from(address)).copied().flatten()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (u8, Sender)> + '_ {
        (0..NULL_ADDRESS).filter_map(|address| Some((address, self.get(address)?)))
    }

    /// Counts `event` if its identifier is J1939 with a legal source address.
    pub(super) fn observe(&mut self, event: &Observed<CanFrame>) {
        // The extended data page is not J1939 on Classic CAN.
        let Some(header) =
            Header::decode(event.value.id()).filter(|header| header.pgn.raw() & 0x2_0000 == 0)
        else {
            return;
        };
        let Some(slot) = self.0.get_mut(usize::from(header.source)) else {
            return;
        };
        let seen = Provenance::from(event);
        let sender = slot.get_or_insert(Sender {
            frames: 0,
            first: seen,
            last: seen,
            received: false,
        });
        sender.frames = sender.frames.saturating_add(1);
        sender.last = seen;
        sender.received |= event.direction == EventDirection::Rx;
    }
}
