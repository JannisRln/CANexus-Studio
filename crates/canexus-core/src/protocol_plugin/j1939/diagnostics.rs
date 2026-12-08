//! Bounded last-observed J1939 diagnostic evidence.
//!
//! DM1 and DM2 are independent full-list observations. Neither a missing
//! broadcast nor DM2 implies that a previously reported DM1 fault cleared.
//! The inventory never issues requests or diagnoses current vehicle health.

use super::{Claim, Dm1, Dtc, Message, Name, Provenance, DM1, DM2};
use std::{collections::BTreeMap, time::Duration};

/// Identifies the list reported by an ECU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Active,
    PreviouslyActive,
}

/// One complete diagnostic list, including the original reporting endpoints.
#[derive(Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub kind: Kind,
    pub source: u8,
    pub destination: Option<u8>,
    /// NAME known without a competing claim when the list was observed.
    pub name: Option<Name>,
    pub first: Provenance,
    pub last: Provenance,
    pub observed_at: Duration,
    pub lamps: u8,
    pub flash: u8,
    /// Capture loss, invalid diagnostics or address changes may have hidden
    /// a subsequent list. This does not alter the original observation.
    pub uncertain: bool,
    dtcs: Vec<Dtc>,
}

impl Snapshot {
    /// Returns the complete reported list in wire order, including duplicates.
    pub fn dtcs(&self) -> &[Dtc] {
        &self.dtcs
    }

    /// Returns elapsed time since the list was observed, without inventing
    /// freshness or device-presence guarantees.
    pub fn age(&self, now: Duration) -> Option<Duration> {
        now.checked_sub(self.observed_at)
    }
}

/// Last complete active and previously active lists at one source address.
#[derive(Default)]
pub struct Ecu {
    pub active: Option<Snapshot>,
    pub previously_active: Option<Snapshot>,
}

impl Ecu {
    fn slot(&mut self, kind: Kind) -> &mut Option<Snapshot> {
        match kind {
            Kind::Active => &mut self.active,
            Kind::PreviouslyActive => &mut self.previously_active,
        }
    }

    fn invalidate(&mut self) {
        for snapshot in [&mut self.active, &mut self.previously_active]
            .into_iter()
            .flatten()
        {
            snapshot.uncertain = true;
        }
    }
}

/// At most two snapshots per legal source address (254 addresses), each
/// bounded by the Classic CAN TP payload limit of 1785 bytes.
/// Retention does not grow with capture duration.
#[derive(Default)]
pub struct Inventory {
    ecus: BTreeMap<u8, Ecu>,
}

impl Inventory {
    /// Returns evidence for one address, if a diagnostic list was observed.
    pub fn ecu(&self, address: u8) -> Option<&Ecu> {
        self.ecus.get(&address)
    }

    /// Iterates diagnostic addresses in ascending order.
    pub fn ecus(&self) -> impl Iterator<Item = (u8, &Ecu)> {
        self.ecus.iter().map(|(&address, ecu)| (address, ecu))
    }

    pub(super) fn invalidate_address(&mut self, address: u8) {
        if let Some(ecu) = self.ecus.get_mut(&address) {
            ecu.invalidate();
        }
    }

    pub(super) fn invalidate_all(&mut self) {
        for ecu in self.ecus.values_mut() {
            ecu.invalidate();
        }
    }

    pub(super) fn observe(&mut self, message: &Message<'_>, claim: Option<Claim>, now: Duration) {
        let kind = match message.pgn.raw() {
            DM1 => Kind::Active,
            DM2 => Kind::PreviouslyActive,
            _ => return,
        };
        let decoded = match kind {
            Kind::Active => message.dm1(),
            Kind::PreviouslyActive => message.dm2(),
        };
        match decoded {
            Ok(Some(list)) => {
                let snapshot = Self::snapshot(message, claim, now, kind, &list);
                *self.ecus.entry(message.source).or_default().slot(kind) = Some(snapshot);
            }
            Err(_) => {
                if let Some(previous) = self
                    .ecus
                    .get_mut(&message.source)
                    .and_then(|ecu| ecu.slot(kind).as_mut())
                {
                    previous.uncertain = true;
                }
            }
            Ok(None) => {}
        }
    }

    fn snapshot(
        message: &Message<'_>,
        claim: Option<Claim>,
        now: Duration,
        kind: Kind,
        list: &Dm1<'_>,
    ) -> Snapshot {
        let ambiguous = claim.is_some_and(|claim| claim.contested || claim.uncertain);
        Snapshot {
            kind,
            source: message.source,
            destination: message.destination,
            name: claim.filter(|_| !ambiguous).map(|claim| claim.name),
            first: message.first,
            last: message.last,
            observed_at: now,
            lamps: list.lamps,
            flash: list.flash,
            uncertain: ambiguous,
            dtcs: list.dtcs().collect(),
        }
    }
}
